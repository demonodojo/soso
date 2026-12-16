//! Ordered overlays for the supported Compose YAML subset.
//! Resolve every input before merging; quote values to prevent a second expansion.
use super::yaml::{self, Campo, Elemento};
use alloc::{format, string::String, vec::Vec};

#[derive(PartialEq)]
enum Nodo {
    Escalar(String),
    Nulo,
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

fn mapa(campos: Vec<Campo<'_>>, nivel: usize, en_environment: bool, servicios: bool) -> Result<Vec<(String, Nodo)>, String> {
    if nivel > 32 {
        return Err("overlay Compose demasiado profundo".into());
    }
    let mut salida = Vec::new();
    for campo in campos {
        clave(campo.clave)?;
        let nodo = if servicios && nivel == 2 && campo.clave == "networks" {
            Nodo::Lista(super::redes_servicio(&campo)?.into_iter().map(ElementoPropio::Texto).collect())
        } else if campo.es_lista() {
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
            Nodo::Mapa(mapa(campo.mapa()?, nivel + 1, nivel == 2 && campo.clave == "environment",
                servicios || (nivel == 0 && campo.clave == "services"))?)
        } else if matches!(campo.valor, "" | "null" | "Null" | "NULL" | "~") {
            // Empty resource declarations are valid maps in the supported subset.
            // Other null semantics are not implemented.
            if en_environment || (nivel == 2 && matches!(campo.clave, "entrypoint" | "command")) {
                Nodo::Nulo
            } else if nivel == 1 {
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

fn ambiente(n: Nodo) -> Result<Nodo, String> {
    match n {
        Nodo::Lista(l) => {
            let mut salida = Vec::new();
            for elemento in l {
                let ElementoPropio::Texto(s) = elemento else {
                    return Err("environment requiere CLAVE=VALOR".into());
                };
                let (k, v) = match s.split_once('=') {
                    Some((k, v)) => (k, Nodo::Escalar(v.into())),
                    None => (s.as_str(), Nodo::Nulo),
                };
                if !crate::clave_valida(k) || k == "SOCKER" || salida.iter().any(|(nombre, _): &(String, Nodo)| nombre == k) {
                    return Err("variable no válida, reservada o repetida".into());
                }
                salida.push((k.into(), v));
            }
            Ok(Nodo::Mapa(salida))
        }
        n @ Nodo::Mapa(_) => Ok(n),
        _ => Err("environment requiere mapa o lista".into()),
    }
}

fn clave_recurso(elemento: &ElementoPropio, campo: &str) -> Result<String, String> {
    let elemento = match elemento {
        ElementoPropio::Texto(s) => Elemento::Texto(s.clone()),
        ElementoPropio::Mapa(m) => Elemento::Mapa(m.clone()),
    };
    if matches!(campo, "secrets" | "configs") {
        use super::recursos::{Tipo, destino};
        let tipo = if campo == "secrets" { Tipo::Secreto } else { Tipo::Config };
        let (source, target) = match &elemento {
            Elemento::Texto(s) => (s.as_str(), None),
            Elemento::Mapa(m) => {
                let get = |key: &str| m.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str());
                (get("source").ok_or("grant sin source")?, get("target"))
            }
        };
        destino(tipo, source, target)
    } else if campo == "ports" {
        let s = super::entrada_puerto(elemento)?;
        let (par, proto) = if let Some(p) = s.strip_suffix("/udp") {
            (p, "udp")
        } else {
            (s.strip_suffix("/tcp").unwrap_or(&s), "tcp")
        };
        let (host, cont) = crate::parsear_publicar(par)?;
        Ok(format!("{host}:{cont}/{proto}"))
    } else {
        let s = super::entrada_volumen(elemento)?;
        let (spec, _) = super::montaje(&s)?;
        let (_, ruta) = spec.split_once(':').ok_or("volumes requiere NOMBRE:/ruta")?;
        // Validate every mount, even one replaced by an overlay.
        if !spec.starts_with('/') { crate::agregar_volumen(&mut Vec::new(), spec)?; }
        Ok(ruta.into())
    }
}

fn unir_recursos(a: &mut Vec<ElementoPropio>, b: Vec<ElementoPropio>, campo: &str) -> Result<(), String> {
    let claves = |lista: &[ElementoPropio]| -> Result<Vec<String>, String> {
        let mut salida = Vec::new();
        for elemento in lista {
            let k = clave_recurso(elemento, campo)?;
            if salida.contains(&k) {
                return Err(format!("recurso repetido en {campo}"));
            }
            salida.push(k);
        }
        Ok(salida)
    };
    let mut existentes = claves(a)?;
    let nuevas = claves(&b)?;
    for (elemento, k) in b.into_iter().zip(nuevas) {
        if let Some(i) = existentes.iter().position(|v| v == &k) {
            a[i] = elemento;
        } else {
            existentes.push(k);
            a.push(elemento);
        }
    }
    Ok(())
}

// Normalize short dependencies before recursive merge so later files can
// replace a condition without dropping unrelated dependency edges.
fn dependencias(n: Nodo) -> Result<Nodo, String> {
    let lista = match n {
        Nodo::Lista(lista) => lista,
        n @ Nodo::Mapa(_) => return Ok(n),
        _ => return Err("depends_on requiere lista o mapa".into()),
    };
    let mut mapa = Vec::new();
    for elemento in lista {
        let ElementoPropio::Texto(nombre) = elemento else {
            return Err("depends_on requiere nombres de servicio".into());
        };
        clave(&nombre)?;
        crate::nombre_valido(&nombre)?;
        if mapa.iter().any(|(k, _)| k == &nombre) {
            return Err(format!("dependencia repetida: {nombre}"));
        }
        mapa.push((nombre, Nodo::Mapa(alloc::vec![
            ("condition".into(), Nodo::Escalar("service_started".into())),
        ])));
    }
    Ok(Nodo::Mapa(mapa))
}

fn fusionar(a: &mut Vec<(String, Nodo)>, b: Vec<(String, Nodo)>, ruta: &str) -> Result<(), String> {
    for (k, nuevo) in b {
        let path = format!("{ruta}/{k}");
        let servicio = ruta.starts_with("/services/") && ruta.matches('/').count() == 2;
        let nuevo = if servicio && k == "environment" {
            ambiente(nuevo)?
        } else if servicio && k == "build" {
            match nuevo {
                Nodo::Escalar(contexto) => Nodo::Mapa(alloc::vec![
                    ("context".into(), Nodo::Escalar(contexto)),
                ]),
                n @ Nodo::Mapa(_) => n,
                _ => return Err("build requiere contexto o mapa".into()),
            }
        } else if servicio && k == "depends_on" {
            dependencias(nuevo)?
        } else if servicio && k == "env_file" {
            match nuevo {
                Nodo::Escalar(s) => Nodo::Lista(alloc::vec![ElementoPropio::Texto(s)]),
                n @ Nodo::Lista(_) => n,
                _ => return Err("env_file requiere ruta o lista".into()),
            }
        } else { nuevo };
        let Some((_, viejo)) = a.iter_mut().find(|(nombre, _)| nombre == &k) else {
            // New service mappings must also be normalized for later overlays.
            let nuevo = match nuevo {
                Nodo::Mapa(m) => {
                    let mut normalizado = Vec::new();
                    fusionar(&mut normalizado, m, &path)?;
                    Nodo::Mapa(normalizado)
                }
                n => n,
            };
            a.push((k, nuevo));
            continue;
        };
        // Compose replaces command and healthcheck.test instead of appending.
        let healthcheck = ruta.starts_with("/services/") && ruta.ends_with("/healthcheck")
            && ruta.matches('/').count() == 3;
        if (servicio && matches!(k.as_str(), "command" | "entrypoint")) || (healthcheck && k == "test") {
            *viejo = nuevo;
            continue;
        }
        let variable = ruta.starts_with("/services/") && ruta.ends_with("/environment") && ruta.matches('/').count() == 3;
        if variable && matches!(&nuevo, Nodo::Escalar(_) | Nodo::Nulo) && matches!(&*viejo, Nodo::Escalar(_) | Nodo::Nulo) {
            *viejo = nuevo;
            continue;
        }
        match (viejo, nuevo) {
            (Nodo::Mapa(a), Nodo::Mapa(b)) => fusionar(a, b, &path)?,
            (Nodo::Escalar(a), Nodo::Escalar(b)) => *a = b,
            (Nodo::Lista(a), Nodo::Lista(b)) if servicio && k == "env_file" => a.extend(b),
            (Nodo::Lista(a), Nodo::Lista(b)) if servicio && matches!(k.as_str(), "ports" | "volumes" | "secrets" | "configs") => {
                unir_recursos(a, b, &k)?;
            }
            (Nodo::Lista(a), Nodo::Lista(b)) if servicio && matches!(k.as_str(), "networks" | "profiles") => {
                for elemento in b {
                    if !a.contains(&elemento) {
                        a.push(elemento);
                    }
                }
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
            Nodo::Nulo => out.push_str(" null\n"),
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
            let expandido = yaml::expandir_anclas(documento)?;
            let lineas = yaml::lineas(&expandido, &variables)?;
            let campos = mapa(yaml::mapa(&lineas)?, 0, false, false)?;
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
    fn dependencias_cortas_y_largas_se_fusionan_por_nombre() {
        let base = "services:\n  app:\n    image: minima\n    depends_on: [job, db]\n  job:\n    image: minima\n  db:\n    image: minima\n";
        let larga = "services:\n  app:\n    depends_on:\n      job:\n        condition: service_completed_successfully\n";
        let corta = "services:\n  app:\n    depends_on: [job]\n";
        let p = parsear_archivos(&[base, larga], "demo", None, "", "").unwrap();
        let app = p.servicios.last().unwrap();
        assert_eq!(app.nombre, "app");
        assert_eq!(app.depende, ["job", "db"]);
        assert_eq!(app.esperar_exito, ["job"]);
        let p = parsear_archivos(&[base, larga, corta], "demo", None, "", "").unwrap();
        let app = p.servicios.last().unwrap();
        assert_eq!(app.depende, ["job", "db"]);
        assert!(app.esperar_exito.is_empty());
        for lista in ["[job, job]", "[missing]", "[app]"] {
            let invalida = corta.replace("[job]", lista);
            assert!(parsear_archivos(&[base, &invalida], "demo", None, "", "").is_err());
        }
        let salud = larga.replace("service_completed_successfully", "service_healthy");
        assert!(parsear_archivos(&[base, &salud], "demo", None, "", "").is_err());
    }

    #[test]
    fn build_corto_solo_reemplaza_el_contexto() {
        let base = "services:\n  app:\n    build: ./app\n";
        let receta = "services:\n  app:\n    build:\n      dockerfile: Dockerfile.dev\n";
        let otro = "services:\n  app:\n    build: ./otro\n";
        for (archivos, contexto) in [
            ([base, receta], "./app"),
            ([receta, otro], "./otro"),
        ] {
            let p = parsear_archivos(&archivos, "demo", None, "", "").unwrap();
            let b = p.servicios[0].build.as_ref().unwrap();
            assert_eq!(b.contexto, contexto);
            assert_eq!(b.fichero, "Dockerfile.dev");
        }
        let escape = receta.replace("Dockerfile.dev", "../Dockerfile");
        assert!(parsear_archivos(&[&escape, otro], "demo", None, "", "").is_err());
        let opcion = receta.replace("dockerfile", "privileged");
        assert!(parsear_archivos(&[base, &opcion], "demo", None, "", "").is_err());
    }

    #[test]
    fn redes_en_mapa_y_lista_no_pierden_restricciones() {
        let base = "services:\n  app:\n    image: minima\n    networks: [backend]\nnetworks:\n  backend: {}\n  front: {}\n";
        let extra = "services:\n  app:\n    networks:\n      backend: {}\n      front:\n";
        for archivos in [[base, extra], [extra, base]] {
            let p = parsear_archivos(&archivos, "demo", None, "", "").unwrap();
            assert_eq!(p.servicios[0].redes, ["demo:backend", "demo:front"]);
        }
        for campo in ["aliases: [api]", "ipv4_address: 10.1.1.2", "priority: 1"] {
            let invalido = extra.replace("front:", &alloc::format!("front:\n        {campo}"));
            assert!(parsear_archivos(&[&invalido, base], "demo", None, "", "").is_err());
        }
        let desconocida = extra.replace("front:", "otra:");
        assert!(parsear_archivos(&[base, &desconocida], "demo", None, "", "").is_err());
    }

    #[test]
    fn merge_unique_resources_and_environment_forms() {
        let base = "services:\n  app:\n    image: minima\n    environment: [A=one, B=keep]\n    ports: [8080:80, 5353:53/udp]\n    volumes: [datos:/data, extra:/extra]\nvolumes:\n  datos: {}\n  extra: {}\n  other: {}\n";
        let overlay = "services:\n  app:\n    environment:\n      A: two\n      C: new\n    ports:\n      - target: 80\n        published: '8080'\n      - '8443:443'\n    volumes:\n      - type: volume\n        source: other\n        target: /data\n";
        let p = parsear_archivos(&[base, overlay], "demo", None, "", "").unwrap();
        let s = &p.servicios[0];
        assert_eq!(s.entorno, ["A=two", "B=keep", "C=new"]);
        assert_eq!(s.tcp, [(8080,80), (8443,443)]);
        assert_eq!(s.udp, [(5353,53)]);
        assert_eq!(s.volumenes[0].0, "demo-other");
        assert_eq!(s.volumenes[1].0, "demo-extra");
        let bad = overlay.replace("published: '8080'", "published: '8080'\n        host_ip: 127.0.0.1");
        assert!(parsear_archivos(&[base, &bad], "demo", None, "", "").is_err());
        let ro = base.replace("datos:/data", "datos:/data:ro");
        assert!(parsear_archivos(&[&ro, overlay], "demo", None, "", "").is_ok());
        let bad = base.replace("datos:/data", "datos:/data:shared");
        assert!(parsear_archivos(&[&bad, overlay], "demo", None, "", "").is_err());
        let bad = overlay.replace("'8443:443'", "'8080:81'");
        assert!(parsear_archivos(&[base, &bad], "demo", None, "", "").is_err());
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
        let p = parsear_archivos(&[base, overlay], "demo", None, "", "").unwrap();
        assert_eq!(p.servicios[0].tcp, [(8080, 80), (8081, 81)]);
        assert!(parsear_archivos(&[], "demo", None, "", "").is_err());
    }
}
