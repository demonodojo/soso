//! Subconjunto YAML de Compose. Cada campo toma prestado su bloque de líneas.
//! Las anclas se normalizan antes de interpretar el subconjunto de Compose.
mod anclas;
pub(super) use anclas::expandir as expandir_anclas;
use alloc::{format, string::String, vec::Vec};

#[derive(Clone, Copy)]
pub(super) struct Linea<'a> {
    n: usize,
    sangria: usize,
    texto: &'a str,
    variables: &'a Variables,
}

// Sólo se abren comillas al comienzo de un escalar. Así un comando como
// 'echo "hola"' conserva sus argumentos y los comentarios no cortan "a # b".
fn separador(texto: &str, objetivo: char) -> Result<Option<usize>, String> {
    let mut cita = None;
    let mut escape = false;
    let mut previo = ' ';
    for (i, c) in texto.char_indices() {
        if escape {
            escape = false;
        } else if let Some(q) = cita {
            if q == '"' && c == '\\' {
                escape = true;
            } else if c == q {
                cita = None;
            }
        } else if c == objetivo && (c != '#' || previo.is_whitespace()) {
            return Ok(Some(i));
        } else if matches!(c, '\'' | '"') && (previo.is_whitespace() || "[,:'".contains(previo)) {
            cita = Some(c);
        }
        previo = c;
    }
    if cita.is_some() {
        return Err("comillas sin cerrar".into());
    }
    Ok(None)
}

pub(super) fn lineas<'a>(
    texto: &'a str,
    variables: &'a Variables,
) -> Result<Vec<Linea<'a>>, String> {
    let mut salida = Vec::new();
    for (i, linea) in texto.trim_start_matches('\u{feff}').lines().enumerate() {
        let n = i + 1;
        if linea.contains(['\t', '\0', '\r']) {
            return Err(format!(
                "línea {n}: usa espacios y texto sin caracteres de control"
            ));
        }
        let fin = separador(linea, '#').map_err(|e| format!("línea {n}: {e}"))?;
        let limpia = linea[..fin.unwrap_or(linea.len())].trim_end();
        let texto = limpia.trim_start_matches(' ');
        if texto.is_empty() || (salida.is_empty() && texto == "---") {
            continue;
        }
        let sangria = limpia.len() - texto.len();
        if salida.is_empty() && sangria != 0 {
            return Err(format!("línea {n}: sangría inesperada"));
        }
        salida.push(Linea {
            n,
            sangria,
            texto,
            variables,
        });
    }
    Ok(salida)
}

pub(super) struct Campo<'a> {
    variables: &'a Variables,
    pub clave: &'a str,
    pub valor: &'a str,
    pub hijos: &'a [Linea<'a>],
    pub n: usize,
}

pub(super) fn mapa<'a>(bloque: &'a [Linea<'a>]) -> Result<Vec<Campo<'a>>, String> {
    mapa_impl(bloque, false)
}

fn mapa_impl<'a>(mut bloque: &'a [Linea<'a>], anclas: bool) -> Result<Vec<Campo<'a>>, String> {
    let mut campos: Vec<Campo> = Vec::new();
    let Some(inicio) = bloque.first() else {
        return Ok(campos);
    };
    while let Some((
        &Linea {
            n,
            sangria,
            texto,
            variables,
        },
        resto,
    )) = bloque.split_first()
    {
        let (clave, cola) = texto
            .split_once(':')
            .ok_or_else(|| format!("línea {n}: falta «:»"))?;
        let clave = clave.trim_end();
        if sangria != inicio.sangria
            || clave.is_empty()
            || (!cola.is_empty() && !cola.starts_with(' '))
        {
            return Err(format!("línea {n}: clave o sangría incorrecta"));
        }
        if campos.iter().any(|c| c.clave == clave) {
            return Err(format!("línea {n}: clave repetida «{clave}»"));
        }
        let valor = cola.trim_start();
        // YAML permite secuencias sin sangría adicional bajo una clave.
        // Sólo consumir los elementos al mismo nivel si la clave no tiene
        // un valor en línea; la próxima clave hermana cierra la secuencia.
        let cabecera_ancla = anclas && valor.starts_with('&') && valor.split_whitespace().count() == 1;
        let secuencia_sin_sangria = (valor.is_empty() || cabecera_ancla)
            && resto.first().is_some_and(|l| l.sangria == sangria && l.texto.starts_with("- "));
        let fin = resto
            .iter()
            .position(|l| l.sangria < sangria
                || (l.sangria == sangria
                    && !(secuencia_sin_sangria && l.texto.starts_with("- "))))
            .unwrap_or(resto.len());
        let (hijos, siguientes) = resto.split_at(fin);
        if !valor.is_empty() && !cabecera_ancla && !hijos.is_empty() {
            return Err(format!("línea {n}: valor y bloque simultáneos"));
        }
        campos.push(Campo {
            variables,
            clave,
            valor,
            hijos,
            n,
        });
        bloque = siguientes;
    }
    Ok(campos)
}

fn literal(s: &str) -> Result<String, String> {
    let s = s.trim();
    if let Some(interior) = s.strip_prefix('\'').and_then(|v| v.strip_suffix('\'')) {
        if interior.replace("''", "").contains('\'') {
            return Err("comilla simple sin escapar".into());
        }
        return Ok(interior.replace("''", "'"));
    }
    if s.starts_with('"') {
        let mut args = crate::lista_json(&format!("[{s}]"))
            .map_err(|_| "cadena entre comillas dobles no válida")?;
        if args.len() != 1 || args[0].contains(['\r', '\n', '\0']) {
            return Err("se esperaba una cadena en una línea".into());
        }
        return Ok(args.remove(0));
    }
    if s.is_empty() || s.starts_with(['[', '{', '&', '*', '!', '|', '>', '\'']) || s.contains(": ")
    {
        return Err(format!("valor vacío o sintaxis YAML no admitida «{s}»"));
    }
    Ok(s.into())
}

/// Scalar or block mapping in a Compose sequence. Flow mappings remain unsupported.
pub(super) enum Elemento {
    Texto(String),
    Mapa(Vec<(String, String)>),
}

impl Campo<'_> {
    pub fn lista_mixta(&self) -> Result<Vec<Elemento>, String> {
        let Some(primera) = self.hijos.first() else {
            return Ok(self.lista()?.into_iter().map(Elemento::Texto).collect());
        };
        let mut salida = Vec::new();
        let mut resto = self.hijos;
        while let Some((l, siguientes)) = resto.split_first() {
            let valor = l.texto.strip_prefix("- ")
                .filter(|_| l.sangria == primera.sangria)
                .ok_or_else(|| format!("línea {}: se esperaba un elemento de lista", l.n))?;
            let fin = siguientes.iter().position(|v| v.sangria <= l.sangria)
                .unwrap_or(siguientes.len());
            let (hijos, cola) = siguientes.split_at(fin);
            let es_mapa = separador(valor, ':')?.is_some_and(|i| {
                let v = &valor[i+1..];
                v.is_empty() || v.starts_with(' ')
            }) && !valor.starts_with(['"', '\'']);
            if es_mapa {
                let mut bloque = Vec::with_capacity(hijos.len() + 1);
                bloque.push(Linea { texto: valor, sangria: l.sangria + 2, ..*l });
                bloque.extend_from_slice(hijos);
                let mut campos = Vec::new();
                for campo in mapa(&bloque)? {
                    if !campo.hijos.is_empty() {
                        return Err(campo.desconocido());
                    }
                    campos.push((String::from(campo.clave), campo.texto()?));
                }
                salida.push(Elemento::Mapa(campos));
            } else {
                if !hijos.is_empty() {
                    return Err(format!("línea {}: bloque bajo un elemento escalar", l.n));
                }
                salida.push(Elemento::Texto(escalar(valor, l.variables)?));
            }
            resto = cola;
        }
        Ok(salida)
    }

    pub fn texto(&self) -> Result<String, String> {
        escalar(self.valor, self.variables)
            .map_err(|e| format!("línea {} ({}): {e}", self.n, self.clave))
    }

    pub fn es_lista(&self) -> bool {
        self.valor.starts_with('[')
            || self
                .hijos
                .first()
                .is_some_and(|l| l.texto.starts_with("- "))
    }

    pub fn lista(&self) -> Result<Vec<String>, String> {
        let mut lista = Vec::new();
        if let Some(primera) = self.hijos.first() {
            for l in self.hijos {
                let valor = l
                    .texto
                    .strip_prefix("- ")
                    .filter(|_| l.sangria == primera.sangria)
                    .ok_or_else(|| format!("línea {}: se esperaba un elemento de lista", l.n))?;
                lista.push(
                    escalar(valor, self.variables).map_err(|e| format!("línea {}: {e}", l.n))?,
                );
            }
        } else {
            let mut resto = self
                .valor
                .strip_prefix('[')
                .and_then(|v| v.strip_suffix(']'))
                .ok_or_else(|| {
                    format!("línea {}: se esperaba una lista en {}", self.n, self.clave)
                })?;
            while !resto.trim().is_empty() {
                let fin = separador(resto, ',')?.unwrap_or(resto.len());
                lista.push(
                    escalar(&resto[..fin], self.variables)
                        .map_err(|e| format!("línea {}: {e}", self.n))?,
                );
                resto = resto.get(fin + 1..).unwrap_or("");
            }
        }
        Ok(lista)
    }

    pub fn mapa(&self) -> Result<Vec<Campo<'_>>, String> {
        if !matches!(self.valor, "" | "{}" | "null" | "Null" | "NULL" | "~") {
            return Err(format!(
                "línea {}: se esperaba un mapa en bloque en {}",
                self.n, self.clave
            ));
        }
        mapa(self.hijos)
    }

    pub fn desconocido(&self) -> String {
        format!("línea {}: clave no admitida «{}»", self.n, self.clave)
    }
}

pub(super) type Variables = Vec<(String, String)>;

fn clave(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .enumerate()
            .all(|(i, b)| b == b'_' || b.is_ascii_alphabetic() || i > 0 && b.is_ascii_digit())
}

pub(super) fn variables(dotenv: &str, entorno: &str) -> Result<Variables, String> {
    let mut vars = Vec::new();
    for (i, linea) in dotenv.lines().enumerate() {
        let n = i + 1;
        let linea = linea.trim();
        if linea.is_empty() || linea.starts_with('#') {
            continue;
        }
        let (k, v) = linea
            .strip_prefix("export ")
            .unwrap_or(linea)
            .split_once('=')
            .ok_or_else(|| format!(".env:{n}: se esperaba CLAVE=VALOR"))?;
        let k = k.trim();
        if !clave(k) || v.contains(['\0', '\r']) {
            return Err(format!(".env:{n}: asignación no válida"));
        }
        let v = v.trim_start();
        let fin = separador(v, '#')
            .map_err(|e| format!(".env:{n}: {e}"))?
            .unwrap_or(v.len());
        let v = v[..fin].trim_end();
        let valor = if v.starts_with(['\'', '"']) {
            literal(v).map_err(|e| format!(".env:{n}: {e}"))?
        } else {
            String::from(v)
        };
        vars.push((k.into(), valor));
    }
    for (k, v) in entorno.lines().filter_map(|l| l.split_once('=')) {
        if clave(k) {
            vars.push((k.into(), v.into()));
        }
    }
    Ok(vars)
}

// Se expande después de separar elementos y quitar comillas. Un valor
// que contenga comas o '#' nunca modifica la estructura YAML.
fn escalar(s: &str, vars: &Variables) -> Result<String, String> {
    let texto = literal(s)?;
    if s.trim_start().starts_with('\'') || !texto.contains('$') {
        return Ok(texto);
    }
    interpolar(&texto, vars)
}

fn interpolar(texto: &str, vars: &Variables) -> Result<String, String> {
    let buscar = |k: &str| vars.iter().rev()
        .find(|(nombre, _)| nombre == k)
        .map(|(_, valor)| valor.as_str());
    let longitud_clave = |s: &str| {
        s.bytes().enumerate()
            .take_while(|(i, b)| *b == b'_' || b.is_ascii_alphabetic()
                || *i > 0 && b.is_ascii_digit())
            .count()
    };
    let mut resto = texto;
    let mut salida = String::new();
    while let Some((prefijo, cola)) = resto.split_once('$') {
        salida.push_str(prefijo);
        if let Some(siguiente) = cola.strip_prefix('$') {
            salida.push('$');
            resto = siguiente;
        } else if let Some(v) = cola.strip_prefix('{') {
            let (expr, siguiente) = v.split_once('}').ok_or("falta cerrar la variable")?;
            let n = longitud_clave(expr);
            let (k, sufijo) = expr.split_at(n);
            if !clave(k) {
                return Err("nombre de variable no válido".into());
            }
            // No interpretar parcialmente expansiones anidadas.
            if sufijo.contains('$') || sufijo.contains('{') {
                return Err("interpolación anidada no soportada".into());
            }
            let valor = buscar(k);
            let no_vacio = valor.filter(|s| !s.is_empty());
            let expandido = if sufijo.is_empty() {
                valor.ok_or_else(|| format!("variable sin definir «{k}»"))?
            } else if let Some(defecto) = sufijo.strip_prefix(":-") {
                no_vacio.unwrap_or(defecto)
            } else if let Some(defecto) = sufijo.strip_prefix('-') {
                valor.unwrap_or(defecto)
            } else if let Some(alternativa) = sufijo.strip_prefix(":+") {
                if no_vacio.is_some() { alternativa } else { "" }
            } else if let Some(alternativa) = sufijo.strip_prefix('+') {
                if valor.is_some() { alternativa } else { "" }
            } else if let Some(mensaje) = sufijo.strip_prefix(":?") {
                no_vacio.ok_or_else(|| format!("variable requerida «{k}»: {mensaje}"))?
            } else if let Some(mensaje) = sufijo.strip_prefix('?') {
                valor.ok_or_else(|| format!("variable requerida «{k}»: {mensaje}"))?
            } else {
                return Err(format!("operador de interpolación no soportado: {sufijo}"));
            };
            salida.push_str(expandido);
            resto = siguiente;
        } else {
            let n = longitud_clave(cola);
            if n == 0 {
                salida.push('$');
                resto = cola;
            } else {
                let (k, siguiente) = cola.split_at(n);
                salida.push_str(buscar(k).ok_or_else(|| format!("variable sin definir «{k}»"))?);
                resto = siguiente;
            }
        }
    }
    salida.push_str(resto);
    Ok(salida)
}

/// Apply one service env_file in order; do not include values in errors.
pub(super) fn env_file(
    texto: &str, proyecto: &Variables, salida: &mut Variables, unset: &mut Vec<String>, raw: bool,
) -> Result<(), String> {
    if texto.len() > 1024 * 1024 {
        return Err("env_file demasiado grande".into());
    }
    for (i, linea) in texto.trim_start_matches('\u{feff}').lines().enumerate() {
        let n = i + 1;
        let error = || format!("env_file línea {n}: asignación no válida o no soportada");
        let linea = if raw { linea.trim_start() } else { linea.trim() };
        if linea.is_empty() || linea.starts_with('#') {
            continue;
        }
        let asignacion = if raw { linea } else { linea.strip_prefix("export ").unwrap_or(linea) };
        let Some((k, v)) = asignacion.split_once('=') else {
            let k = if raw { asignacion.trim() } else {
                let fin = separador(asignacion, '#').map_err(|_| error())?.unwrap_or(asignacion.len());
                asignacion[..fin].trim()
            };
            if !clave(k) || k == "SOCKER" { return Err(error()); }
            salida.retain(|(nombre, _)| nombre != k);
            if !unset.iter().any(|nombre| nombre == k) { unset.push(k.into()); }
            continue;
        };
        let k = k.trim();
        if !clave(k) || k == "SOCKER" {
            return Err(error());
        }
        unset.retain(|nombre| nombre != k);
        if raw {
            if v.contains(['\n', '\r', '\0']) {
                return Err(error());
            }
            poner_variable(salida, k, v.into());
            continue;
        }
        let v = v.trim_start();
        let fin = separador(v, '#').map_err(|_| error())?.unwrap_or(v.len());
        let v = v[..fin].trim_end();
        let valor = if v.starts_with('\'') {
            literal(v).map_err(|_| error())?
        } else {
            // Previous file assignments are available for interpolation;
            // the project interpolation environment has priority.
            let mut vars = salida.clone();
            vars.extend(proyecto.iter().cloned());
            let texto = if v.starts_with('"') {
                literal(v).map_err(|_| error())?
            } else {
                String::from(v)
            };
            interpolar(&texto, &vars).map_err(|_| error())?
        };
        if valor.contains(['\n', '\r', '\0']) {
            return Err(error());
        }
        poner_variable(salida, k, valor);
    }
    Ok(())
}

pub(super) fn poner_variable(vars: &mut Variables, k: &str, valor: String) {
    if let Some((_, v)) = vars.iter_mut().find(|(nombre, _)| nombre == k) {
        *v = valor;
    } else {
        vars.push((k.into(), valor));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interpolacion_compose_operadores_y_escape() {
        let v = variables("EMPTY=\nNAME=dotenv", "NAME=entorno\n").unwrap();
        for (entrada, esperado) in [
            ("$NAME", "entorno"),
            ("${NAME}", "entorno"),
            ("${EMPTY:-d}", "d"),
            ("${EMPTY-d}", ""),
            ("${MISSING-d}", "d"),
            ("${NAME:+yes}", "yes"),
            ("${EMPTY:+yes}", ""),
            ("${EMPTY+yes}", "yes"),
            ("${MISSING+yes}", ""),
            ("${EMPTY?required}", ""),
            ("${NAME:?required}", "entorno"),
            ("$$NAME", "$NAME"),
            ("$$${NAME}", "$entorno"),
            ("'${NAME}'", "${NAME}"),
            ("x$NAME/y", "xentorno/y"),
        ] {
            assert_eq!(escalar(entrada, &v).unwrap(), esperado, "{entrada}");
        }
        for entrada in [
            "$MISSING", "${MISSING}", "${EMPTY:?required}",
            "${MISSING?required}", "${NAME/foo}", "${MISSING:-${NAME}}",
        ] {
            assert!(escalar(entrada, &v).is_err(), "{entrada}");
        }
    }
}
