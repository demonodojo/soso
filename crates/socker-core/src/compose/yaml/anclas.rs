//! Resolve bounded YAML anchors before Compose interpolation.
//! Supports mapping keys, whole scalar/list aliases and mapping merge keys;
//! references inside sequence elements and arbitrary YAML tags are not supported.
use super::{lineas, mapa_impl, Campo, Linea};
use alloc::{borrow::Cow, format, string::String, vec::Vec};

const MAX_BYTES: usize = 1024 * 1024;
const MAX_DEPTH: usize = 32;
const MAX_ANCHORS: usize = 128;

#[derive(Clone)]
enum Nodo {
    Valor(String),
    Mapa(Vec<(String, Nodo)>),
    Secuencia(Vec<(usize, String)>),
}

impl Nodo {
    fn peso(&self) -> usize {
        match self {
            Self::Valor(v) => v.len().saturating_add(32),
            Self::Mapa(m) => m.iter().fold(32usize, |n, (k, v)| {
                n.saturating_add(k.len()).saturating_add(v.peso()).saturating_add(80)
            }),
            Self::Secuencia(l) => l.iter().fold(32usize, |n, (i, v)| {
                n.saturating_add(*i).saturating_add(v.len()).saturating_add(80)
            }),
        }
    }

    fn profundidad(&self) -> usize {
        match self {
            Self::Mapa(m) => 1 + m.iter().map(|(_, v)| v.profundidad()).max().unwrap_or(0),
            _ => 1,
        }
    }
}

struct Estado {
    anclas: Vec<(String, Nodo)>,
    presupuesto: usize,
}

fn nombre(s: &str) -> Result<&str, String> {
    if s.is_empty() || s.len() > 64 || !s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')) {
        return Err("nombre de ancla YAML no válido".into());
    }
    Ok(s)
}

fn referencia(s: &str) -> Result<&str, String> {
    nombre(s.strip_prefix('*').ok_or("se esperaba un alias YAML")?)
}

impl Estado {
    fn cobrar(&mut self, n: usize) -> Result<(), String> {
        self.presupuesto = self.presupuesto.checked_sub(n).ok_or("expansión de anclas YAML demasiado grande")?;
        Ok(())
    }

    fn copiar(&mut self, k: &str) -> Result<Nodo, String> {
        let i = self.anclas.iter().position(|(id, _)| id == k)
            .ok_or_else(|| format!("alias YAML desconocido o adelantado: {k}"))?;
        let peso = self.anclas[i].1.peso();
        self.cobrar(peso)?;
        Ok(self.anclas[i].1.clone())
    }

    fn registrar(&mut self, k: &str, n: &Nodo) -> Result<(), String> {
        if self.anclas.len() >= MAX_ANCHORS || self.anclas.iter().any(|(id, _)| id == k) {
            return Err("ancla YAML repetida o límite de anclas alcanzado".into());
        }
        self.cobrar(n.peso())?;
        self.anclas.push((k.into(), n.clone()));
        Ok(())
    }

    fn mapa(&mut self, lineas: &[Linea<'_>], nivel: usize) -> Result<Nodo, String> {
        if nivel > MAX_DEPTH {
            return Err("mapa YAML demasiado profundo".into());
        }
        let mut explicitos = Vec::new();
        let mut heredados: Vec<(String, Nodo)> = Vec::new();
        for campo in mapa_impl(lineas, true)? {
            if campo.clave == "<<" {
                if !campo.hijos.is_empty() {
                    return Err("merge YAML requiere un alias o lista en línea de alias".into());
                }
                let refs = if let Some(l) = campo.valor.strip_prefix('[').and_then(|v| v.strip_suffix(']')) {
                    l.split(',').map(str::trim).collect::<Vec<_>>()
                } else {
                    alloc::vec![campo.valor]
                };
                for r in refs {
                    let Nodo::Mapa(m) = self.copiar(referencia(r)?)? else {
                        return Err("merge YAML sólo admite mapas".into());
                    };
                    for (k, n) in m {
                        if !heredados.iter().any(|(id, _)| id == &k) {
                            heredados.push((k, n));
                        }
                    }
                }
            } else {
                if campo.clave.starts_with(['&', '*', '!','\'','"']) {
                    return Err("clave YAML no soportada en documento con anclas".into());
                }
                let n = self.campo(&campo, nivel + 1)?;
                explicitos.push((String::from(campo.clave), n));
            }
        }
        heredados.retain(|(k, _)| !explicitos.iter().any(|(id, _)| id == k));
        heredados.extend(explicitos);
        let nodo = Nodo::Mapa(heredados);
        if nodo.profundidad() + nivel > MAX_DEPTH {
            return Err("expansión YAML demasiado profunda".into());
        }
        Ok(nodo)
    }

    fn campo(&mut self, c: &Campo<'_>, nivel: usize) -> Result<Nodo, String> {
        let mut valor = c.valor;
        let mut ancla = None;
        if let Some(resto) = valor.strip_prefix('&') {
            let fin = resto.find(char::is_whitespace).unwrap_or(resto.len());
            ancla = Some(nombre(&resto[..fin])?);
            valor = resto[fin..].trim_start();
        }
        let n = if valor.starts_with('*') {
            if !c.hijos.is_empty() || ancla.is_some() {
                return Err("alias YAML con bloque o ancla no soportado".into());
            }
            self.copiar(referencia(valor)?)?
        } else if !c.hijos.is_empty() {
            if !valor.is_empty() {
                return Err("ancla YAML con valor y bloque simultáneos".into());
            }
            if c.hijos[0].texto.starts_with("- ") {
                let base = c.hijos[0].sangria;
                let mut lista = Vec::new();
                for l in c.hijos {
                    if l.sangria < base || marcador(l.texto) {
                        return Err("ancla/alias dentro de secuencia YAML no soportado".into());
                    }
                    lista.push((l.sangria - base, l.texto.into()));
                }
                Nodo::Secuencia(lista)
            } else {
                self.mapa(c.hijos, nivel)?
            }
        } else if valor == "{}" {
            Nodo::Mapa(Vec::new())
        } else {
            Nodo::Valor(valor.into())
        };
        if let Some(k) = ancla {
            self.registrar(k, &n)?;
        }
        Ok(n)
    }
}

// Inspect syntax only, never interpolated values or quoted scalar contents.
fn marcador(s: &str) -> bool {
    let s = s.strip_prefix("- ").unwrap_or(s);
    if s.starts_with(['&', '*']) {
        return true;
    }
    s.split_once(':').is_some_and(|(k, v)| {
        k.trim_end() == "<<" || (v.starts_with(' ') && v.trim_start().starts_with(['&', '*']))
    })
}

fn emitir(m: &[(String, Nodo)], nivel: usize, salida: &mut String) -> Result<(), String> {
    let sangria = " ".repeat(nivel);
    for (k, n) in m {
        salida.push_str(&format!("{sangria}{k}:"));
        match n {
            Nodo::Valor(v) if v.is_empty() => salida.push('\n'),
            Nodo::Valor(v) => salida.push_str(&format!(" {v}\n")),
            Nodo::Mapa(m) if m.is_empty() => salida.push_str(" {}\n"),
            Nodo::Mapa(m) => {
                salida.push('\n');
                emitir(m, nivel + 2, salida)?;
            }
            Nodo::Secuencia(l) => {
                salida.push('\n');
                for (i, v) in l {
                    salida.push_str(&format!("{}{v}\n", " ".repeat(nivel + 2 + i)));
                    if salida.len() > MAX_BYTES {
                        return Err("expansión YAML demasiado grande".into());
                    }
                }
            }
        }
        if salida.len() > MAX_BYTES {
            return Err("expansión YAML demasiado grande".into());
        }
    }
    Ok(())
}

pub(in super::super) fn expandir(texto: &str) -> Result<Cow<'_, str>, String> {
    let variables = Vec::new();
    let lineas = lineas(texto, &variables)?;
    if !lineas.iter().any(|l| marcador(l.texto)) {
        return Ok(Cow::Borrowed(texto));
    }
    if texto.len() > MAX_BYTES {
        return Err("documento YAML con anclas demasiado grande".into());
    }
    let mut estado = Estado { anclas: Vec::new(), presupuesto: MAX_BYTES };
    let Nodo::Mapa(m) = estado.mapa(&lineas, 0)? else { unreachable!() };
    let mut salida = String::new();
    emitir(&m, 0, &mut salida)?;
    Ok(Cow::Owned(salida))
}

#[cfg(test)]
mod tests {
    use super::super::super::{parsear, parsear_archivos, parsear_con_entorno};
    use alloc::string::String;

    #[test]
    fn herencia_mapas_alias_y_precedencia() {
        let yaml = r#"x-base: &base
  image: minima
  environment: &env
    MODE: dev
    TOKEN: $TOKEN
  command: &cmd [echo, old]
x-extra: &extra
  image: other
  cpus: 0.5
services:
  app:
    <<: [*base, *extra]
    command: [echo, new]
  worker:
    image: minima
    environment: *env
    command: *cmd
"#;
        let p = parsear_con_entorno(yaml, "demo", None, "", "TOKEN=x # y, $NO\n").unwrap();
        let app = &p.servicios[0];
        assert_eq!(app.imagen, "minima");
        assert_eq!(app.cpu_pct, 50);
        assert_eq!(app.entorno, ["MODE=dev", "TOKEN=x # y, $NO"]);
        assert_eq!(app.comando, ["echo", "new"]);
        assert_eq!(p.servicios[1].comando, ["echo", "old"]);
        assert_eq!(p.servicios[1].entorno, app.entorno);
    }

    #[test]
    fn anclas_no_cruzan_documentos_ni_evaden_validacion() {
        let base = "x-base: &base\n  image: minima\nservices:\n  app:\n    <<: *base\n";
        let overlay = "services:\n  app:\n    <<: *base\n";
        assert!(parsear_archivos(&[base, overlay], "demo", None, "", "").is_err());
        for yaml in [
            "x-a: &a\n  <<: *a\nservices:\n  app:\n    <<: *a\n",
            "x-a: &a {}\nx-b: &a {}\nservices:\n  app:\n    image: minima\n",
            "x-a: &a 1\nservices:\n  app:\n    <<: *a\n",
            "services:\n  app:\n    <<: *unknown\n",
            "x-a: &a\n  image: minima\n  privileged: true\nservices:\n  app:\n    <<: *a\n",
            "x-a: &a minima\nservices:\n  app:\n    image: *a\n    image: minima\n",
            "x-a: &a echo\nservices:\n  app:\n    image: minima\n    command:\n      - *a\n",
        ] {
            assert!(parsear(yaml, "demo", None).is_err(), "{yaml}");
        }
        let mut bomb = String::from("x-a0: &a0\n  value: text\n");
        for i in 1..24 {
            bomb.push_str(&alloc::format!("x-a{i}: &a{i}\n  left: *a{}\n  right: *a{}\n", i-1, i-1));
        }
        bomb.push_str("services:\n  app:\n    image: minima\n");
        assert!(parsear(&bomb, "demo", None).is_err());
    }
}
