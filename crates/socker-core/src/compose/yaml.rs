//! Subconjunto YAML de Compose. Cada campo toma prestado su bloque de líneas.
//! Sin recursión ni resolución de referencias o etiquetas.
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

pub(super) fn mapa<'a>(mut bloque: &'a [Linea<'a>]) -> Result<Vec<Campo<'a>>, String> {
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
        let secuencia_sin_sangria = valor.is_empty()
            && resto.first().is_some_and(|l| l.sangria == sangria && l.texto.starts_with("- "));
        let fin = resto
            .iter()
            .position(|l| l.sangria < sangria
                || (l.sangria == sangria
                    && !(secuencia_sin_sangria && l.texto.starts_with("- "))))
            .unwrap_or(resto.len());
        let (hijos, siguientes) = resto.split_at(fin);
        if !valor.is_empty() && !hijos.is_empty() {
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

impl Campo<'_> {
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
    let mut resto = texto.as_str();
    let mut salida = String::new();
    while let Some((prefijo, cola)) = resto.split_once('$') {
        salida.push_str(prefijo);
        if let Some(v) = cola.strip_prefix('{') {
            let (expr, siguiente) = v.split_once('}').ok_or("falta cerrar la variable")?;
            let (k, defecto) = expr
                .split_once(":-")
                .map_or((expr, None), |(k, v)| (k, Some(v)));
            if !clave(k) {
                return Err("nombre de variable no válido".into());
            }
            let valor = vars
                .iter()
                .rev()
                .find(|(nombre, _)| nombre == k)
                .map(|(_, valor)| valor.as_str())
                .filter(|v| !v.is_empty() || defecto.is_none())
                .or(defecto)
                .ok_or_else(|| format!("variable sin definir «{k}»"))?;
            salida.push_str(valor);
            resto = siguiente;
        } else {
            salida.push('$');
            resto = cola.strip_prefix('$').unwrap_or(cola);
        }
    }
    salida.push_str(resto);
    Ok(salida)
}
