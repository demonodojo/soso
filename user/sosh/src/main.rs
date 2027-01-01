//! sosh: la shell de soso. Pipes (`|`) y redirecciones (`<`, `>`, `>>`).
//! Una línea puede ser un pipeline de comandos de /bin, más los builtins
//! `exit`, `help`, `cd`, `pwd`, `wifi` y `ask`.
//!
//! **Señales y trabajos:** la shell captura SIGINT (Ctrl-C interrumpe lo que
//! ella misma esté haciendo, como un `ask`) e ignora SIGTSTP y SIGQUIT. Sus
//! hijos nacen con todo por defecto, así que Ctrl-Z para al trabajo en primer
//! plano: queda en la lista de `jobs` y se reanuda con `fg` o `bg`.
//!
//! **Guiones:** `sosh /ruta` ejecuta una orden por línea (comentarios `#`, sin
//! prompt). En la misma línea: `;`, `&&` y `||` con el código de salida del
//! paso anterior.
//!
//! **Lo que no sabe hacer lo dice** ([N-010](../../../docs/self-improvement/native/N-010.md)):
//! segundo plano (`&`) y variables (`$`) se **rechazan con un mensaje**, igual
//! que `>` o `>>` en un paso del pipeline que no es el último (ahí la salida va
//! al tubo). La salida de emergencia es entrecomillar.
//!
//! **Diagnósticos por stderr:** los mensajes de la propia shell (sintaxis,
//! `cd` o `fg` que fallan, lo rechazado) van al fd 2, así que `cd /nope 2> f`
//! los manda a `f` igual que el error de cualquier comando. La salida de los
//! comandos sigue en el fd 1.
//!
//! `ask` es el único que se resuelve **antes** de tokenizar: todo lo que va
//! detrás es el texto de la pregunta, con sus comillas, sus tildes y sus `|` o
//! `>` si los lleva. Cualquier otro camino los interpretaría como pipe o
//! redirección, y no hay forma de escaparlos en esta shell.

#![no_std]
#![no_main]

extern crate alloc;

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use libsoso::linea::Lector;
use libsoso::{abi, errno_str, print, println, senal, sys};

libsoso::entry!(main);

const PROMPT: &str = "$ ";
/// Demonio de sesión de máquina (modelo residente entre preguntas y SSH).
const ASKD: &str = "/bin/soso-llm";
const ASK_ADDR: &str = "127.0.0.1:7420";
const VOZD: &str = "/bin/soso-voz";
const PROTO_FIN: u8 = 0xFF;
const LINE_MAX: usize = 1024;
/// Tope de un fichero de guion leído entero en memoria.
const SCRIPT_MAX: usize = 256 * 1024;
const CONF: &str = "/etc/llm.conf";
const PAQ_COMANDOS: &str = "/var/paquetes/comandos";

/// ET_EXEC de soso: cabecera y PT_LOAD en 0x400000 (p_offset 0).
const ELF_BASE: usize = 0x400000;
const PT_LOAD: u32 = 1;
const PAGE: usize = 4096;

fn load_u16(p: *const u8) -> u16 {
    unsafe { core::ptr::read_unaligned(p.cast()) }
}
fn load_u32(p: *const u8) -> u32 {
    unsafe { core::ptr::read_unaligned(p.cast()) }
}
fn load_u64(p: *const u8) -> u64 {
    unsafe { core::ptr::read_unaligned(p.cast()) }
}

/// Falta cada página de los PT_LOAD **antes** de `/tmp/sosh-ready`.
/// Si el ELF perezoso no puede resolver una página, morimos sin marca y
/// init no confirma OTA.
fn prefault_imagen() {
    let base = ELF_BASE as *const u8;
    unsafe {
        if *base != 0x7f || *base.add(1) != b'E' || *base.add(2) != b'L' || *base.add(3) != b'F' {
            return;
        }
        let phoff = load_u64(base.add(32)) as usize;
        let phentsize = load_u16(base.add(54)) as usize;
        let phnum = load_u16(base.add(56)) as usize;
        if phentsize < 56 || phnum == 0 || phnum > 16 || phoff > 64 * 1024 {
            return;
        }
        for i in 0..phnum {
            let ph = base.add(phoff + i * phentsize);
            if load_u32(ph) != PT_LOAD {
                continue;
            }
            let vaddr = load_u64(ph.add(16)) as usize;
            let memsz = load_u64(ph.add(40)) as usize;
            if memsz == 0 || memsz > 32 * 1024 * 1024 {
                continue;
            }
            let end = vaddr.saturating_add(memsz);
            let mut page = vaddr & !(PAGE - 1);
            while page < end {
                let _ = core::ptr::read_volatile(page as *const u8);
                match page.checked_add(PAGE) {
                    Some(n) => page = n,
                    None => break,
                }
            }
        }
    }
}

/// Marca ligada a *esta* instancia (`pid=N`). init no confirma OTA con
/// un fichero viejo, un banner, ni un write ignorado.
fn escribir_marca_listo(prefault_ms: i64) {
    let t0 = sys::uptime_ms();
    let mkdir_r = sys::mkdir("/tmp");
    if mkdir_r < 0 {
        let mut st = abi::Stat::default();
        if sys::stat("/tmp", &mut st) < 0 {
            println!("sosh: mkdir /tmp falló ({mkdir_r}); sin marca OTA");
            return;
        }
    }
    let fd = sys::open("/tmp/sosh-ready", abi::O_WRONLY);
    if fd < 0 {
        println!("sosh: open /tmp/sosh-ready falló ({fd}); sin marca OTA");
        return;
    }
    let pid = sys::getpid();
    let linea = format!("pid={pid}\n");
    let n = sys::write(fd as u64, linea.as_bytes());
    let close_r = sys::close(fd as u64);
    if n < linea.len() as i64 {
        println!("sosh: write marca falló ({n}); sin marca OTA");
        return;
    }
    if close_r < 0 {
        println!("sosh: close marca falló ({close_r}); sin marca OTA");
        return;
    }
    let marca_ms = sys::uptime_ms().saturating_sub(t0);
    libsoso::logln!("sosh: marca lista pid={pid} prefault={prefault_ms}ms write={marca_ms}ms");
}

// En un servicio de Socker el fd 1 es el log. El servicio conserva su
// grupo para que stop alcance también a los comandos de un guion.
fn servicio_socker() -> bool {
    !sys::isatty(1) && !sys::isatty(0) && sys::getenv("SOCKER", &mut [0u8; 64]) > 0
}

fn main(args: &[alloc::string::String]) -> u8 {
    let shell_pgid = sys::getpid();
    if !servicio_socker() {
        let _ = sys::setsid();
        let _ = sys::tcsetpgrp(shell_pgid);
    }
    // Ctrl-C no mata a la shell: interrumpe su espera (`EINTR`) y deja el bit
    // en `senal::tomar`. Ctrl-Z y Ctrl-\ no le hacen nada. Los hijos no heredan
    // nada de esto (`spawn` lo devuelve todo al defecto).
    let _ = senal::capturar(abi::SIGINT);
    let _ = senal::ignorar(abi::SIGTSTP);
    let _ = senal::ignorar(abi::SIGQUIT);
    // `sosh -c 'orden'`: lo que lanza `ssh soso 'orden'`. Sin banner: la
    // salida es la de la orden y nada más, y el código es el de la última.
    if args.first().map(|a| a.as_str()) == Some("-c") {
        let Some(texto) = args.get(1) else {
            println!("sosh: -c necesita una orden");
            return 2;
        };
        return ejecutar_texto(texto.as_bytes());
    }
    // La orden `wifi`, relanzada con permiso (ver `wifi_con_permiso`).
    if args.first().map(|a| a.as_str()) == Some("--wifi") {
        match args.get(1).map(|a| a.as_str()) {
            Some("inicio") => wifi_setup_si_hace_falta(),
            resto => ejecutar_wifi(resto.unwrap_or("")),
        }
        return 0;
    }
    println!("sosh — escribe 'help' para la ayuda");
    let t0 = sys::uptime_ms();
    prefault_imagen();
    let prefault_ms = sys::uptime_ms().saturating_sub(t0);
    if args.is_empty() {
        escribir_marca_listo(prefault_ms);
        wifi_setup_si_hace_falta();
    }
    if let Some(path) = args.first() {
        return ejecutar_guion(path);
    }
    let mut lector = Lector::new().con_hook_ptt(hook_ptt);
    cargar_historico(&mut lector);
    loop {
        recoger_trabajos();
        let _ = senal::tomar(abi::SIGINT);
        print!("{PROMPT}");
        match lector.siguiente() {
            Ok(Some(cmd)) => {
                guardar_en_historico(&cmd);
                if let Some(code) = ejecutar(&cmd, None).0 {
                    return code;
                }
            }
            Ok(None) => return 0,
            Err(e) => {
                println!("sosh: tty: {}", errno_str(e));
                return 1;
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TokenKind {
    Word,
    /// `N>&M`: el descriptor `fd` pasa a apuntar donde `dup`.
    RedirectDup,
    Pipe,
    RedirectOut,
    RedirectAppend,
    RedirectIn,
    RedirectClose,
    Semicolon,
    AndAnd,
    OrOr,
}

#[derive(Clone)]
struct Token {
    kind: TokenKind,
    word: String,
    /// Descriptor destino (1–3) para redirecciones; 0 en palabras y pipes.
    fd: u64,
    /// La palabra traía `*` o `?` **fuera** de comillas: hay que expandirla.
    ///
    /// Se marca en el tokenizador y no se mira el texto después, porque
    /// después ya no se sabe si el `*` venía entrecomillado (T64).
    con_comodin: bool,
}

#[derive(Clone)]
enum RedirSpec {
    Tty,
    Log,
    Closed,
    Path(String, u64),
    /// «Apunta a donde apunte el descriptor N» (`2>&1`).
    ///
    /// Se resuelve **después** de montar todas las redirecciones, así que
    /// `cmd 2>&1 >f` y `cmd >f 2>&1` hacen lo mismo. En POSIX **no**: allí el
    /// orden manda y el primero deja stderr en la tty. Es una divergencia
    /// declarada, no un descuido — `CmdSpec` guarda una ranura por descriptor y
    /// conservar el orden pediría otra estructura.
    Dup(u64),
}

struct CmdSpec {
    prog: String,
    /// Los argumentos **separados**, tal como salieron del tokenizador.
    ///
    /// Antes se volvían a juntar con espacios aquí y el hijo los recibía en una
    /// sola cadena, así que una ruta con un espacio dentro era imposible de
    /// pasar aunque el tokenizador la hubiera reconocido bien (T62). Las
    /// palabras ya estaban separadas: lo único que hacía falta era no tirarlas.
    args: Vec<String>,
    stdin: RedirSpec,
    stdout: RedirSpec,
    stderr: RedirSpec,
    log: RedirSpec,
    /// `NOMBRE=valor` delante del comando: sólo para este hijo, encima del
    /// entorno de la sesión.
    env: Vec<String>,
}

/// Parte la línea en palabras y operadores, respetando comillas (T64).
///
/// Reglas, elegidas en la ficha y no ampliables sin volver a decidirlas:
///
/// - `'…'` es literal hasta la comilla de cierre; **dentro no hay escapes**.
/// - `"…"` es literal salvo `\"` y `\\`.
/// - Fuera de comillas, `\X` da `X` literal: `\ ` es un espacio y `\|` una barra.
/// - Una comilla sin cerrar es un **error**, no una palabra a medias.
///
/// Las comillas se quitan del resultado. sosh no expande variables, así que
/// `'` y `"` hacen hoy lo mismo; se aceptan las dos porque quien escriba la
/// otra recibiría la comilla dentro del argumento y un fallo que no se parece
/// a su causa.
/// Lo que `sosh` **no** sabe hacer, dicho en voz alta.
///
/// Es la semántica declarada de
/// [N-010](../../../docs/self-improvement/native/N-010.md): antes estos
/// operadores se colaban como argumentos del comando, así que una línea que
/// pedía una cosa hacía otra **sin decirlo**. Un guion que los usara parecía
/// colgarse, y el diagnóstico costaba caro.
///
/// La salida de emergencia es entrecomillar, igual que el `-F` de `grep`: si
/// de verdad quieres el carácter, `"a;b"` lo da.
const SEGUNDO_PLANO: &str = "no sé ejecutar en segundo plano (&); cada comando termina antes del siguiente";
const DUPLICAR: &str = "tras >& sólo entiendo un dígito (2>&1) o un guion (>&-)";
const VARIABLES: &str = "no expando variables ($); entrecomíllalo si es literal";

fn tokenize(line: &str) -> Result<Vec<Token>, &'static str> {
    let mut tokens = Vec::new();
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        if c.is_whitespace() {
            continue;
        }
        match c {
            '|' => {
                if chars.peek() == Some(&'|') {
                    chars.next();
                    tokens.push(Token {
                        kind: TokenKind::OrOr,
                        word: String::new(),
                        fd: 0,
                        con_comodin: false,
                    });
                } else {
                    tokens.push(Token {
                        kind: TokenKind::Pipe,
                        word: String::new(),
                        fd: 0,
                        con_comodin: false,
                    });
                }
            }
            '&' => {
                if chars.peek() == Some(&'&') {
                    chars.next();
                    tokens.push(Token {
                        kind: TokenKind::AndAnd,
                        word: String::new(),
                        fd: 0,
                        con_comodin: false,
                    });
                } else {
                    return Err(SEGUNDO_PLANO);
                }
            }
            ';' => tokens.push(Token {
                kind: TokenKind::Semicolon,
                word: String::new(),
                fd: 0,
                con_comodin: false,
            }),
            '>' => {
                let mut destino_dup = 0u64;
                let kind = if chars.peek() == Some(&'>') {
                    chars.next();
                    TokenKind::RedirectAppend
                } else if chars.peek() == Some(&'&') {
                    chars.next();
                    match chars.next() {
                        Some('-') => TokenKind::RedirectClose,
                        Some(d) if d.is_ascii_digit() => {
                            destino_dup = d.to_digit(10).unwrap_or(0) as u64;
                            TokenKind::RedirectDup
                        }
                        _ => return Err(DUPLICAR),
                    }
                } else {
                    TokenKind::RedirectOut
                };
                tokens.push(Token {
                    kind,
                    // El destino de un `>&N` viaja en `word`: es lo único
                    // variable que lleva ese token, y añadir un campo a `Token`
                    // para usarlo en un caso de cada cien es peor negocio.
                    word: if kind == TokenKind::RedirectDup {
                        format!("{destino_dup}")
                    } else {
                        String::new()
                    },
                    fd: 1,
                    con_comodin: false,
                });
            }
            '<' => tokens.push(Token {
                kind: TokenKind::RedirectIn,
                word: String::new(),
                fd: 0,
                con_comodin: false,
            }),
            _ => {
                let mut word = String::new();
                let mut entrecomillada = false;
                let mut con_comodin = false;
                // El primer carácter ya se consumió: se trata igual que el
                // resto para que `"a"b` y `a"b"` den los dos `ab`.
                let mut pendiente = Some(c);
                loop {
                    let ch = match pendiente.take() {
                        Some(ch) => ch,
                        None => match chars.peek() {
                            Some(&nc)
                                if nc.is_whitespace()
                                    || nc == '|'
                                    || nc == '>'
                                    || nc == '<'
                                    // `echo hola; ls`: sin esto el `;` se
                                    // quedaba pegado a la palabra y la línea
                                    // entera era un solo `echo`.
                                    || nc == ';' =>
                            {
                                break
                            }
                            Some(_) => chars.next().unwrap(),
                            None => break,
                        },
                    };
                    match ch {
                        '\'' => {
                            entrecomillada = true;
                            loop {
                                match chars.next() {
                                    Some('\'') => break,
                                    Some(x) => word.push(x),
                                    None => return Err("comilla simple sin cerrar"),
                                }
                            }
                        }
                        '"' => {
                            entrecomillada = true;
                            loop {
                                match chars.next() {
                                    Some('"') => break,
                                    Some('\\') => match chars.next() {
                                        // Sólo `\"` y `\\`: lo demás se queda
                                        // literal, barra incluida, para que
                                        // una ruta no se coma sus separadores.
                                        Some(x @ ('"' | '\\')) => word.push(x),
                                        Some(x) => {
                                            word.push('\\');
                                            word.push(x);
                                        }
                                        None => return Err("comilla doble sin cerrar"),
                                    },
                                    Some(x) => word.push(x),
                                    None => return Err("comilla doble sin cerrar"),
                                }
                            }
                        }
                        '\\' => {
                            entrecomillada = true;
                            match chars.next() {
                                Some(x) => word.push(x),
                                None => return Err("barra invertida al final de la línea"),
                            }
                        }
                        // Sin comillas, `*` y `$` sólo pueden ser una
                        // intención que esta shell no cumple. Dejarlos pasar
                        // daba respuestas que parecen hechos: `ls *.rs` decía
                        // «*.rs: no existe», que suena a que no hay ficheros.
                        // `*` y `?` sin comillas se expanden después, contra
                        // el directorio. Con comillas son literales, que es la
                        // salida de emergencia de siempre en esta shell.
                        '*' | '?' => {
                            con_comodin = true;
                            word.push(ch);
                        }
                        '$' => return Err(VARIABLES),
                        x => word.push(x),
                    }
                }
                // Un dígito suelto pegado a `>` es un descriptor… salvo que
                // viniera entrecomillado, en cuyo caso es una palabra.
                if !entrecomillada && word.len() == 1 {
                    if let Some(d) = word.chars().next().and_then(|ch| ch.to_digit(10)) {
                        if (1..=3).contains(&d) && chars.peek() == Some(&'>') {
                            chars.next();
                            let fd = d as u64;
                            let mut destino_dup = 0u64;
                            let kind = if chars.peek() == Some(&'>') {
                                chars.next();
                                TokenKind::RedirectAppend
                            } else if chars.peek() == Some(&'&') {
                                chars.next();
                                match chars.next() {
                                    Some('-') => TokenKind::RedirectClose,
                                    Some(d) if d.is_ascii_digit() => {
                                        destino_dup = d.to_digit(10).unwrap_or(0) as u64;
                                        TokenKind::RedirectDup
                                    }
                                    _ => return Err(DUPLICAR),
                                }
                            } else {
                                TokenKind::RedirectOut
                            };
                            tokens.push(Token {
                                kind,
                                word: if kind == TokenKind::RedirectDup {
                                    format!("{destino_dup}")
                                } else {
                                    String::new()
                                },
                                fd,
                                con_comodin: false,
                            });
                            continue;
                        }
                    }
                }
                tokens.push(Token {
                    kind: TokenKind::Word,
                    word,
                    fd: 0,
                    con_comodin,
                });
            }
        }
    }
    Ok(tokens)
}

/// `NOMBRE=…` con un nombre de variable válido (`[A-Za-z_][A-Za-z0-9_]*`).
fn es_asignacion(w: &str) -> bool {
    let Some((k, _)) = w.split_once('=') else {
        return false;
    };
    let mut cs = k.chars();
    matches!(cs.next(), Some(c) if c.is_ascii_alphabetic() || c == '_')
        && cs.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Entorno de la sesión (`CLAVE=valor`), el que heredan los hijos.
///
/// Arranca con el que el kernel dio a esta shell y lo cambian `export`,
/// `unset` y una asignación suelta. Se pasa entero en cada `spawn`: con un
/// entorno explícito el kernel ya no hereda el del padre, y el de la shell
/// en el kernel no cambia nunca.
static mut ENTORNO: Option<Vec<String>> = None;

fn entorno() -> &'static mut Vec<String> {
    #[allow(static_mut_refs)]
    let e = unsafe { &mut ENTORNO };
    e.get_or_insert_with(|| {
        let mut buf = alloc::vec![0u8; 4096];
        loop {
            let n = sys::getenv("", &mut buf);
            if n < 0 {
                return Vec::new();
            }
            let n = n as usize;
            if n <= buf.len() {
                let texto = core::str::from_utf8(&buf[..n]).unwrap_or("");
                return texto
                    .lines()
                    .filter(|l| l.contains('='))
                    .map(String::from)
                    .collect();
            }
            buf.resize(n, 0);
        }
    })
}

/// Pone `asignacion` (`CLAVE=valor`) en `env`, sustituyendo la clave si estaba.
fn fijar_en(env: &mut Vec<String>, asignacion: &str) {
    let clave = asignacion.split_once('=').map(|(k, _)| k).unwrap_or(asignacion);
    env.retain(|l| l.split_once('=').map(|(k, _)| k) != Some(clave));
    env.push(String::from(asignacion));
}

/// El entorno de un hijo: el de la sesión con las asignaciones de su línea.
fn entorno_para(extra: &[String]) -> Vec<String> {
    let mut env = entorno().clone();
    for a in extra {
        fijar_en(&mut env, a);
    }
    env
}

fn imprimir_entorno() {
    for l in entorno().iter() {
        println!("{l}");
    }
}

fn parse(tokens: &[Token]) -> Result<Vec<CmdSpec>, &'static str> {
    let mut segments: Vec<Vec<&Token>> = Vec::new();
    segments.push(Vec::new());
    for t in tokens {
        if t.kind == TokenKind::Pipe {
            segments.push(Vec::new());
        } else {
            segments.last_mut().unwrap().push(t);
        }
    }

    let mut cmds = Vec::new();
    for seg in segments {
        if seg.is_empty() {
            return Err("comando vacío en el pipeline");
        }
        let mut stdin = RedirSpec::Tty;
        let mut stdout = RedirSpec::Tty;
        let mut stderr = RedirSpec::Tty;
        let mut log = RedirSpec::Log;
        let mut words = Vec::new();
        let mut i = 0usize;
        while i < seg.len() {
            let tok = &seg[i];
            match tok.kind {
                TokenKind::RedirectIn => {
                    i += 1;
                    let path = seg.get(i).ok_or("falta fichero tras <")?;
                    if path.kind != TokenKind::Word {
                        return Err("falta fichero tras <");
                    }
                    stdin = RedirSpec::Path(path.word.clone(), abi::O_RDONLY);
                    i += 1;
                }
                TokenKind::RedirectDup => {
                    let destino: u64 = tok.word.parse().unwrap_or(9);
                    if !(0..=3).contains(&destino) {
                        return Err("sólo se puede duplicar 0, 1, 2 o 3");
                    }
                    if destino == tok.fd {
                        return Err("un descriptor no puede duplicarse a sí mismo");
                    }
                    let spec = RedirSpec::Dup(destino);
                    match tok.fd {
                        1 => stdout = spec,
                        2 => stderr = spec,
                        3 => log = spec,
                        _ => return Err("descriptor de redirección inválido"),
                    }
                    i += 1;
                }
                TokenKind::RedirectOut => {
                    i += 1;
                    let path = seg.get(i).ok_or("falta fichero tras >")?;
                    if path.kind != TokenKind::Word {
                        return Err("falta fichero tras >");
                    }
                    // `>` crea o trunca, como promete el manual: sin
                    // `O_CREAT` no se puede crear un fichero que no exista y
                    // sin `O_TRUNC` el kernel conserva la cola del contenido
                    // anterior (N-001), así que `cat > f` dejaba basura
                    // detrás de lo escrito.
                    let spec = RedirSpec::Path(
                        path.word.clone(),
                        abi::O_WRONLY | abi::O_CREAT | abi::O_TRUNC,
                    );
                    match tok.fd {
                        1 => stdout = spec,
                        2 => stderr = spec,
                        3 => log = spec,
                        _ => return Err("descriptor de redirección inválido"),
                    }
                    i += 1;
                }
                TokenKind::RedirectAppend => {
                    i += 1;
                    let path = seg.get(i).ok_or("falta fichero tras >>")?;
                    if path.kind != TokenKind::Word {
                        return Err("falta fichero tras >>");
                    }
                    let spec = RedirSpec::Path(
                        path.word.clone(),
                        abi::O_WRONLY | abi::O_CREAT | abi::O_APPEND,
                    );
                    match tok.fd {
                        1 => stdout = spec,
                        2 => stderr = spec,
                        3 => log = spec,
                        _ => return Err("descriptor de redirección inválido"),
                    }
                    i += 1;
                }
                TokenKind::RedirectClose => {
                    match tok.fd {
                        1 => stdout = RedirSpec::Closed,
                        2 => stderr = RedirSpec::Closed,
                        3 => log = RedirSpec::Closed,
                        _ => return Err("descriptor de redirección inválido"),
                    }
                    i += 1;
                }
                TokenKind::Word => {
                    words.push(tok.word.as_str());
                    i += 1;
                }
                TokenKind::Pipe
                | TokenKind::Semicolon
                | TokenKind::AndAnd
                | TokenKind::OrOr => return Err("sintaxis inválida"),
            }
        }
        if words.is_empty() {
            return Err("sin comando");
        }
        // `NOMBRE=valor cmd`: las asignaciones del principio van al entorno de
        // ese comando. Sin comando detrás (`NOMBRE=valor` solo) cambian el de
        // la sesión, como un `export`.
        let asignaciones = words.iter().take_while(|w| es_asignacion(w)).count();
        let asignadas: Vec<String> = words[..asignaciones].iter().map(|w| String::from(*w)).collect();
        let words = &words[asignaciones..];
        let (prog, args, env) = match words.split_first() {
            None => (String::from("export"), asignadas, Vec::new()),
            Some((p, resto)) => (
                p.to_string(),
                resto.iter().map(|w| String::from(*w)).collect(),
                asignadas,
            ),
        };
        cmds.push(CmdSpec {
            prog,
            args,
            stdin,
            stdout,
            stderr,
            log,
            env,
        });
    }
    Ok(cmds)
}

#[derive(Clone, Copy)]
enum ChainLink {
    Always,
    And,
    Or,
}

/// Expande las palabras con comodines contra el sistema de ficheros.
///
/// **Un patrón que no casa con nada es un error**, no se pasa tal cual. Bash
/// hace lo contrario por omisión, y eso es justo lo que N-010 vino a quitar de
/// esta shell: `ls *.rs` sin ficheros `.rs` le entregaba a `ls` la cadena
/// `*.rs` y salía «*.rs: no existe», que suena a un hecho sobre el disco
/// cuando lo que pasa es que no había nada que expandir.
///
/// Sólo el **último** componente lleva comodín: `/tmp/*.txt` vale, `a/*/b` no.
/// Lo segundo pide recorrer el árbol y no lo pide nadie todavía.
fn expandir_comodines(tokens: Vec<Token>) -> Result<Vec<Token>, String> {
    let mut out = Vec::with_capacity(tokens.len());
    for t in tokens {
        if !t.con_comodin || t.kind != TokenKind::Word {
            out.push(t);
            continue;
        }
        let (dir, patron) = match t.word.rfind('/') {
            Some(i) => (&t.word[..=i], &t.word[i + 1..]),
            None => ("", t.word.as_str()),
        };
        if libsoso::glob::tiene_comodin(dir) {
            return Err(format!(
                "sólo el último componente puede llevar comodín: {}",
                t.word
            ));
        }
        let base = if dir.is_empty() { "." } else { dir };
        let mut casan = listar_que_casan(base, patron);
        if casan.is_empty() {
            return Err(format!("ningún fichero casa con {}", t.word));
        }
        // En orden, para que dos ejecuciones den lo mismo: `getdents` no
        // promete ninguno.
        casan.sort();
        for nombre in casan {
            out.push(Token {
                kind: TokenKind::Word,
                word: format!("{dir}{nombre}"),
                fd: 0,
                con_comodin: false,
            });
        }
    }
    Ok(out)
}

/// Nombres de `dir` que casan con `patron`.
fn listar_que_casan(dir: &str, patron: &str) -> Vec<String> {
    let mut out = Vec::new();
    let fd = sys::open(dir, abi::O_RDONLY);
    if fd < 0 {
        return out;
    }
    let mut ents = [abi::Dirent::default(); 16];
    loop {
        let n = sys::getdents(fd as u64, &mut ents);
        if n <= 0 {
            break;
        }
        for e in &ents[..n as usize / abi::DIRENT_SIZE] {
            let Ok(nombre) = core::str::from_utf8(e.name_bytes()) else {
                continue;
            };
            if nombre == "." || nombre == ".." {
                continue;
            }
            // Los ocultos sólo salen si el patrón empieza por punto, como en
            // cualquier shell: si no, `rm *` se llevaría la configuración.
            if nombre.starts_with('.') && !patron.starts_with('.') {
                continue;
            }
            if libsoso::glob::casa(nombre, patron) {
                out.push(String::from(nombre));
            }
        }
    }
    sys::close(fd as u64);
    out
}

fn split_chain(tokens: &[Token]) -> Result<Vec<(ChainLink, Vec<Token>)>, &'static str> {
    let mut out = Vec::new();
    let mut cur = Vec::new();
    let mut next_link = ChainLink::Always;
    for t in tokens {
        match t.kind {
            TokenKind::Semicolon => {
                if cur.is_empty() {
                    return Err("comando vacío en la cadena");
                }
                out.push((next_link, core::mem::take(&mut cur)));
                next_link = ChainLink::Always;
            }
            TokenKind::AndAnd => {
                if cur.is_empty() {
                    return Err("comando vacío en la cadena");
                }
                out.push((next_link, core::mem::take(&mut cur)));
                next_link = ChainLink::And;
            }
            TokenKind::OrOr => {
                if cur.is_empty() {
                    return Err("comando vacío en la cadena");
                }
                out.push((next_link, core::mem::take(&mut cur)));
                next_link = ChainLink::Or;
            }
            _ => cur.push(t.clone()),
        }
    }
    if cur.is_empty() {
        if out.is_empty() {
            return Ok(out);
        }
        return Err("comando vacío al final");
    }
    out.push((next_link, cur));
    Ok(out)
}

/// Mensaje de la propia shell, por **stderr** (fd 2).
///
/// Un diagnóstico no es salida del programa, y así las redirecciones lo
/// alcanzan: con `cd /nope 2> f` el error va a `f` (antes salía por stdout y
/// `2>` no lo tocaba). `println!` de libsoso escribe siempre en el fd 1, así
/// que aquí se escribe a mano; no hay `eprintln!`.
fn sosh_msg(ctx: Option<usize>, msg: &str) {
    let linea = if let Some(n) = ctx {
        format!("sosh: línea {n}: {msg}\n")
    } else {
        format!("sosh: {msg}\n")
    };
    let _ = sys::write_all(2, linea.as_bytes());
}

fn leer_fichero_script(path: &str) -> Result<Vec<u8>, i64> {
    let mut st = abi::Stat::default();
    let sr = sys::stat(path, &mut st);
    if sr < 0 {
        return Err(sr);
    }
    let size = st.size as usize;
    if size > SCRIPT_MAX {
        return Err(-abi::EINVAL);
    }
    let fd = sys::open(path, abi::O_RDONLY);
    if fd < 0 {
        return Err(fd);
    }
    let mut buf = alloc::vec![0u8; size];
    if size == 0 {
        let _ = sys::close(fd as u64);
        return Ok(buf);
    }
    let mut off = 0usize;
    while off < size {
        let n = sys::read(fd as u64, &mut buf[off..]);
        if n <= 0 {
            let _ = sys::close(fd as u64);
            return Err(if n < 0 { n } else { -abi::EIO });
        }
        off += n as usize;
    }
    let _ = sys::close(fd as u64);
    Ok(buf)
}

fn ejecutar_guion(path: &str) -> u8 {
    let data = match leer_fichero_script(path) {
        Ok(d) => d,
        Err(e) => {
            sosh_msg(None, &format!("{}: {}", path, errno_str(e)));
            return 1;
        }
    };
    ejecutar_texto(&data)
}

/// Ejecuta las líneas de un guion (o de `-c`) y devuelve el código de la
/// última orden, o el de `exit`.
fn ejecutar_texto(data: &[u8]) -> u8 {
    let mut ultimo = 0u8;
    let mut n = 1usize;
    for raw in data.split(|&b| b == b'\n') {
        let raw = if raw.last() == Some(&b'\r') {
            &raw[..raw.len().saturating_sub(1)]
        } else {
            raw
        };
        let line = core::str::from_utf8(raw).unwrap_or("");
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            n += 1;
            continue;
        }
        let (exit_shell, code) = ejecutar(trimmed, Some(n));
        ultimo = code;
        if let Some(c) = exit_shell {
            return c;
        }
        n += 1;
    }
    ultimo
}

fn open_redir(spec: &RedirSpec) -> Result<u64, i64> {
    match spec {
        RedirSpec::Tty => Ok(abi::FD_INHERIT_TTY),
        RedirSpec::Log => Ok(abi::FD_KERNEL_LOG),
        RedirSpec::Closed => Ok(abi::FD_CLOSED),
        RedirSpec::Path(path, flags) => {
            let fd = sys::open(path, *flags);
            if fd < 0 { Err(fd) } else { Ok(fd as u64) }
        }
        // Una duplicación no abre nada: apunta a un descriptor que el
        // pipeline ya ha montado, así que se resuelve allí y no aquí.
        RedirSpec::Dup(_) => Ok(abi::FD_INHERIT_TTY),
    }
}

/// Resuelve un `N>&M` contra los descriptores ya montados.
///
/// `montados` es la ranura de cada descriptor (0–3) **tal como está en este
/// punto**: se resuelve el 3 primero, luego el 2 y por último el 1, así que
/// `2>&3 3>f` y `1>&2 2>f` siguen el destino ya montado. Un encadenado que
/// vuelva hacia atrás (`3>&2 2>&1`) no es fiel, y está declarado junto con el
/// resto de la divergencia de orden en `RedirSpec`.
fn resolver_dup(spec: &RedirSpec, montados: [u64; 4], actual: u64) -> u64 {
    match spec {
        RedirSpec::Dup(n) => montados.get(*n as usize).copied().unwrap_or(actual),
        _ => actual,
    }
}

/// Abre una redirección y **anota** el descriptor si de verdad es un fichero.
///
/// Los centinelas (`FD_INHERIT_TTY`, `FD_CLOSED`, una duplicación) no son
/// descriptores que haya que cerrar. Lo abre a medias un `spawn` que luego
/// falla (`cmd-que-no-existe > f`) se queda en la tabla de la shell hasta el
/// reinicio: con MAX_FDS=256, doscientos comandos mal escritos dejaban de
/// poder redirigir.
fn abrir_redir(spec: &RedirSpec, abiertos: &mut Vec<u64>) -> Result<u64, i64> {
    let fd = open_redir(spec)?;
    if matches!(spec, RedirSpec::Path(..)) {
        abiertos.push(fd);
    }
    Ok(fd)
}

/// Informa del fallo y suelta los descriptores y tubos que la shell abrió
/// para este pipeline. Las ranuras de pipes ya transferidas no se cierran:
/// su número puede haberse reutilizado para otro descriptor.
fn abortar_pipeline(
    msg: &str,
    ctx: Option<usize>,
    abiertos: &mut Vec<u64>,
    pipes: &[(u64, u64)],
) -> u8 {
    sosh_msg(ctx, msg);
    for fd in abiertos.drain(..) {
        let _ = sys::close(fd);
    }
    for &(lectura, escritura) in pipes {
        if lectura != abi::FD_CLOSED { let _ = sys::close(lectura); }
        if escritura != abi::FD_CLOSED { let _ = sys::close(escritura); }
    }
    1
}

/// Retira un extremo al terminar el spawn de su etapa. Los pipes (a
/// diferencia de los leases v12 de fichero) se mueven al hijo. Si una
/// redirección sustituyó el extremo, sigue siendo nuestro y hay que cerrarlo.
fn terminar_extremo_pipe(extremo: &mut u64, stdio: &[u64; 4]) {
    let fd = core::mem::replace(extremo, abi::FD_CLOSED);
    if fd != abi::FD_CLOSED && !stdio.contains(&fd) {
        let _ = sys::close(fd);
    }
}

fn resolver_ejecutable(prog: &str) -> String {
    if prog.starts_with('/') {
        return prog.to_string();
    }
    let en_bin = format!("/bin/{prog}");
    let fd = sys::open(&en_bin, abi::O_RDONLY);
    if fd >= 0 {
        let _ = sys::close(fd as u64);
        return en_bin;
    }
    if let Some(ruta) = lookup_paquete(prog) {
        return ruta;
    }
    en_bin
}

fn lookup_paquete(cmd: &str) -> Option<String> {
    let fd = sys::open(PAQ_COMANDOS, abi::O_RDONLY);
    if fd < 0 {
        return None;
    }
    let mut buf = [0u8; 512];
    let mut acum = Vec::new();
    loop {
        let n = sys::read(fd as u64, &mut buf);
        if n <= 0 {
            break;
        }
        acum.extend_from_slice(&buf[..n as usize]);
        if acum.len() > 16 * 1024 {
            break;
        }
    }
    let _ = sys::close(fd as u64);
    let text = core::str::from_utf8(&acum).ok()?;
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let mut it = line.split_whitespace();
        let nombre = it.next()?;
        let ruta = it.next()?;
        if nombre == cmd {
            return Some(ruta.into());
        }
    }
    None
}

fn ejecutar_pipeline(cmds: &[CmdSpec], ctx: Option<usize>) -> u8 {
    let n = cmds.len();
    let servicio = servicio_socker();
    // `> f` en un paso que no es el último no tiene a quién escribir: ha
    // lanzado su salida al tubo. Antes se ignoraba en silencio y el fichero
    // ni se creaba; se dice, como el resto de lo que sosh no hace (N-010).
    for cmd in &cmds[..n.saturating_sub(1)] {
        if matches!(cmd.stdout, RedirSpec::Path(..)) {
            sosh_msg(
                ctx,
                &format!(
                    "{}: en un pipeline, `>` y `>>` van en el último comando",
                    cmd.prog
                ),
            );
            return 1;
        }
    }
    let mut pipes = Vec::new();
    let mut abiertos: Vec<u64> = Vec::new();
    for _ in 0..n.saturating_sub(1) {
        match sys::pipe() {
            Ok(pair) => pipes.push(pair),
            Err(e) => {
                let msg = format!("pipe: {}", errno_str(e));
                return abortar_pipeline(&msg, ctx, &mut abiertos, &pipes);
            }
        }
    }

    let mut pids = Vec::new();
    for (i, cmd) in cmds.iter().enumerate() {
        let stdin_fd = if i == 0 {
            match abrir_redir(&cmd.stdin, &mut abiertos) {
                Ok(fd) => fd,
                Err(e) => {
                    let msg = format!("{}: {}", cmd.prog, errno_str(e));
                    return abortar_pipeline(&msg, ctx, &mut abiertos, &pipes);
                }
            }
        } else if matches!(cmd.stdin, RedirSpec::Path(..)) {
            // `< f` en un paso intermedio manda el fichero, no el tubo. Se
            // cierra el extremo de lectura que ya no usa nadie para que el
            // paso de la izquierda reciba SIGPIPE en vez de quedarse
            // bloqueado escribiendo a un tubo sin lectores.
            terminar_extremo_pipe(&mut pipes[i - 1].0, &[abi::FD_CLOSED; 4]);
            match abrir_redir(&cmd.stdin, &mut abiertos) {
                Ok(fd) => fd,
                Err(e) => {
                    let msg = format!("{}: {}", cmd.prog, errno_str(e));
                    return abortar_pipeline(&msg, ctx, &mut abiertos, &pipes);
                }
            }
        } else {
            pipes[i - 1].0
        };

        let stdout_fd = if i + 1 == n {
            match abrir_redir(&cmd.stdout, &mut abiertos) {
                Ok(fd) => fd,
                Err(e) => {
                    let msg = format!("{}: {}", cmd.prog, errno_str(e));
                    return abortar_pipeline(&msg, ctx, &mut abiertos, &pipes);
                }
            }
        } else {
            pipes[i].1
        };

        let path = resolver_ejecutable(&cmd.prog);

        let stderr_fd = match abrir_redir(&cmd.stderr, &mut abiertos) {
            Ok(fd) => fd,
            Err(e) => {
                let msg = format!("{}: {}", cmd.prog, errno_str(e));
                return abortar_pipeline(&msg, ctx, &mut abiertos, &pipes);
            }
        };
        let log_fd = match abrir_redir(&cmd.log, &mut abiertos) {
            Ok(fd) => fd,
            Err(e) => {
                let msg = format!("{}: {}", cmd.prog, errno_str(e));
                return abortar_pipeline(&msg, ctx, &mut abiertos, &pipes);
            }
        };

        let mut argv: Vec<&str> = Vec::with_capacity(cmd.args.len() + 1);
        argv.push(path.as_str());
        argv.extend(cmd.args.iter().map(|a| a.as_str()));
        // `2>&1` y `3>&1`: el hijo recibe un array de descriptores, así que
        // duplicar es pasar el mismo número dos veces. Se resuelve de dentro
        // hacia fuera (3, 2, 1) para que lo duplicado sea el destino ya
        // montado: `1>&2 2>f` manda stdout al fichero de stderr.
        // spawn mueve los descriptores. Duplica el log para poder seguir
        // usándolo en la siguiente orden y respeta las redirecciones explícitas.
        let (stdin_fd, stdout_fd, stderr_fd) = if servicio {
            let cerrado = |fd| if fd == abi::FD_INHERIT_TTY { abi::FD_CLOSED } else { fd };
            let salida = if stdout_fd == abi::FD_INHERIT_TTY && matches!(cmd.stdout, RedirSpec::Tty) {
                let copia = sys::dup(1);
                if copia < 0 {
                    return abortar_pipeline(errno_str(copia), ctx, &mut abiertos, &pipes);
                }
                abiertos.push(copia as u64);
                copia as u64
            } else {
                stdout_fd
            };
            (cerrado(stdin_fd), salida, cerrado(stderr_fd))
        } else {
            (stdin_fd, stdout_fd, stderr_fd)
        };
        let mut montados = [stdin_fd, stdout_fd, stderr_fd, log_fd];
        let log_fd = resolver_dup(&cmd.log, montados, log_fd);
        montados[3] = log_fd;
        let stderr_fd = resolver_dup(&cmd.stderr, montados, stderr_fd);
        montados[2] = stderr_fd;
        let stdout_fd = resolver_dup(&cmd.stdout, montados, stdout_fd);
        let env = entorno_para(&cmd.env);
        let env: Vec<&str> = env.iter().map(|s| s.as_str()).collect();
        let stdio = [stdin_fd, stdout_fd, stderr_fd, log_fd];
        // En SosoFS v12 la sesión no puede apagar la máquina: se pide para
        // estos dos programas, y el kernel lo concede sólo a los de esta
        // versión de soso. Un kernel que no conoce la petición la ignora.
        if matches!(path.as_str(), "/bin/halt" | "/bin/reboot") {
            let _ = sys::cap_request(abi::CAP_SHUTDOWN);
        }
        let contenedores = path == "/bin/socker";
        if contenedores {
            let _ = sys::cap_request(abi::CAP_CONTAINER_ADMIN);
        }
        let mut pid = sys::spawn_io_full(&path, &argv, &env, stdio);
        // Sin el permiso, `socker ls` o `socker logs` siguen sirviendo.
        if contenedores && (pid == -(abi::EACCES as i64) || pid == -(abi::EPERM as i64)) {
            pid = sys::spawn_io_full(&path, &argv, &env, stdio);
        }
        if pid < 0 {
            let msg = format!("{}: {}", cmd.prog, errno_str(pid));
            return abortar_pipeline(&msg, ctx, &mut abiertos, &pipes);
        }
        pids.push(pid);
        if i > 0 {
            terminar_extremo_pipe(&mut pipes[i - 1].0, &stdio);
        }
        if i + 1 < n {
            terminar_extremo_pipe(&mut pipes[i].1, &stdio);
        }
        // Legacy stdio transfer moves descriptors; v12 delegates a fresh
        // lease and deliberately retains the original in the parent.
        // Close only descriptors opened for this command, immediately
        // after spawn and before another open can reuse a moved slot.
        // EBADF is expected for moved legacy descriptors.
        for fd in abiertos.drain(..) {
            let _ = sys::close(fd);
        }
    }

    if !servicio && let Some(&first) = pids.first() {
        for &pid in &pids {
            let _ = sys::setpgid(pid as u64, first as u64);
        }
        let _ = sys::tcsetpgrp(first as u64);
    }

    let hijos: Vec<(String, u64)> = cmds
        .iter()
        .zip(pids.iter())
        .map(|(c, &p)| (c.prog.clone(), p as u64))
        .collect();
    let pgid = pids.first().map(|&p| p as u64).unwrap_or(0);
    esperar_trabajo(hijos, pgid, texto_de(cmds), None, ctx)
}

/// Espera a los procesos de un trabajo en primer plano (en orden) e informa
/// de cómo acabó cada uno. Si Ctrl-Z lo para, la shell recupera la tty y el
/// trabajo pasa a la lista de `jobs` (`id` si ya estaba en ella).
fn esperar_trabajo(
    hijos: Vec<(String, u64)>,
    pgid: u64,
    texto: String,
    id: Option<usize>,
    ctx: Option<usize>,
) -> u8 {
    let shell_pgid = sys::getpid();
    let n = hijos.len();
    let mut ultimo = 0u8;
    let mut crashes: Vec<(String, u64, u8)> = Vec::new();
    let mut parados: Vec<(String, u64)> = Vec::new();
    for (i, (prog, pid)) in hijos.into_iter().enumerate() {
        if !parados.is_empty() {
            parados.push((prog, pid));
            continue;
        }
        match esperar_hijo(pid) {
            Ok(Fin::Parado) => parados.push((prog, pid)),
            Ok(Fin::Salio(code)) => {
                if servicio_socker() {
                    // dup comparte el contenido del fichero pero copia la posición.
                    let _ = sys::seek(1, 0, abi::SEEK_END);
                }
                informar_salida(&prog, code, i + 1 == n);
                if matches!(code, 101 | 255) && prog != "notifybug" && prog != "/bin/notifybug" {
                    crashes.push((prog, pid, code));
                }
                ultimo = code;
            }
            Err(e) => {
                sosh_msg(ctx, &format!("wait: {}", errno_str(e)));
                ultimo = 1;
            }
        }
    }
    if !servicio_socker() {
        let _ = sys::tcsetpgrp(shell_pgid);
    }
    for (programa, pid, code) in crashes {
        enviar_informe_crash(&programa, pid, code);
    }
    if !parados.is_empty() {
        let id = guardar_trabajo(id, pgid, parados, texto.clone());
        println!("\nsosh: [{id}] detenido  {texto}");
        return abi::exit_by_signal(abi::SIGTSTP as u8);
    }
    ultimo
}

fn informar_salida(prog: &str, code: u8, ultimo_del_pipeline: bool) {
    match code {
        0 => {}
        130 => println!("sosh: [{prog} interrumpido]"),
        // `cat grande | head`: que el de la izquierda muera por SIGPIPE es lo
        // normal cuando el de la derecha ya tiene bastante.
        141 if !ultimo_del_pipeline => {}
        c => match abi::nombre_senal(u64::from(c.wrapping_sub(128))).filter(|_| c > 128) {
            Some(nombre) => println!("sosh: [{prog} salió con código {c} (SIG{nombre})]"),
            None => println!("sosh: [{prog} salió con código {c}]"),
        },
    }
}

fn texto_de(cmds: &[CmdSpec]) -> String {
    let partes: Vec<String> = cmds
        .iter()
        .map(|c| {
            let mut t = c.prog.clone();
            for a in &c.args {
                t.push(' ');
                t.push_str(a);
            }
            t
        })
        .collect();
    partes.join(" | ")
}

enum Fin {
    Salio(u8),
    Parado,
}

/// Espera a un hijo concreto: termina o se para. Los demás hijos que mueran
/// mientras tanto se recogen en el prompt (`recoger_trabajos`).
fn esperar_hijo(pid: u64) -> Result<Fin, i64> {
    loop {
        match sys::waitpid(pid as i64, abi::WUNTRACED) {
            Ok(Some((_, abi::WAIT_STOP, _))) => return Ok(Fin::Parado),
            Ok(Some((_, abi::WAIT_EXIT, code))) => return Ok(Fin::Salio(code)),
            Ok(_) => {}
            Err(e) if e == -abi::EINTR => {}
            Err(e) => return Err(e),
        }
    }
}

// ---- trabajos (Ctrl-Z, jobs, fg, bg) ----

struct Trabajo {
    id: usize,
    pgid: u64,
    /// Procesos que quedan vivos: (programa, pid).
    hijos: Vec<(String, u64)>,
    texto: String,
    en_marcha: bool,
}

/// La shell es de un solo hilo: la lista no necesita candado.
static mut TRABAJOS: Vec<Trabajo> = Vec::new();

#[allow(static_mut_refs)]
fn trabajos() -> &'static mut Vec<Trabajo> {
    unsafe { &mut TRABAJOS }
}

fn guardar_trabajo(id: Option<usize>, pgid: u64, hijos: Vec<(String, u64)>, texto: String) -> usize {
    let lista = trabajos();
    let id = id.unwrap_or_else(|| lista.iter().map(|t| t.id).max().unwrap_or(0) + 1);
    lista.push(Trabajo { id, pgid, hijos, texto, en_marcha: false });
    id
}

/// Recoge los hijos que hayan terminado (trabajos en segundo plano, askd…) y
/// avisa de los trabajos que ya no tienen procesos.
fn recoger_trabajos() {
    while let Ok(Some((pid, _, code))) = sys::waitpid(-1, abi::WNOHANG) {
        for t in trabajos().iter_mut() {
            if let Some(i) = t.hijos.iter().position(|(_, p)| *p == pid) {
                let (prog, _) = t.hijos.remove(i);
                if t.hijos.is_empty() {
                    informar_salida(&prog, code, true);
                }
            }
        }
    }
    trabajos().retain(|t| {
        if t.hijos.is_empty() {
            println!("sosh: [{}] terminado  {}", t.id, t.texto);
        }
        !t.hijos.is_empty()
    });
}

/// `""` → el último; `"2"` o `"%2"` → ese.
fn elegir_trabajo(arg: &str) -> Result<usize, String> {
    let lista = trabajos();
    if arg.is_empty() {
        return if lista.is_empty() {
            Err(String::from("no hay trabajos"))
        } else {
            Ok(lista.len() - 1)
        };
    }
    let n: usize = arg
        .trim_start_matches('%')
        .parse()
        .map_err(|_| format!("{arg}: no es un número de trabajo"))?;
    lista
        .iter()
        .position(|t| t.id == n)
        .ok_or_else(|| format!("{arg}: no existe ese trabajo"))
}

fn builtin_jobs() -> u8 {
    for t in trabajos().iter() {
        let estado = if t.en_marcha { "en marcha" } else { "detenido" };
        println!("[{}] {estado}  {}", t.id, t.texto);
    }
    0
}

/// `fg` (primer plano) o `bg` (segundo plano): SIGCONT al grupo del trabajo.
fn builtin_continuar(arg: &str, primer_plano: bool, ctx: Option<usize>) -> u8 {
    let orden = if primer_plano { "fg" } else { "bg" };
    let idx = match elegir_trabajo(arg) {
        Ok(i) => i,
        Err(msg) => {
            sosh_msg(ctx, &format!("{orden}: {msg}"));
            return 1;
        }
    };
    if !primer_plano {
        let t = &mut trabajos()[idx];
        let _ = sys::kill(-(t.pgid as i64), abi::SIGCONT);
        t.en_marcha = true;
        println!("[{}] {} &", t.id, t.texto);
        return 0;
    }
    let t = trabajos().remove(idx);
    println!("{}", t.texto);
    let _ = sys::tcsetpgrp(t.pgid);
    let _ = sys::kill(-(t.pgid as i64), abi::SIGCONT);
    esperar_trabajo(t.hijos, t.pgid, t.texto, Some(t.id), ctx)
}

/// Dispara notifybug sin esperar al handshake HTTPS: la shell recupera el
/// prompt enseguida y el informe recoge el backtrace y los logs persistidos.
fn enviar_informe_crash(programa: &str, pid: u64, code: u8) {
    let mensaje = format!("crash de usuario: {programa} pid={pid} wait_code={code}");
    let argv = ["/bin/notifybug", "--auto-crash", mensaje.as_str()];
    let r = sys::spawn_io_full(
        "/bin/notifybug",
        &argv,
        &[],
        [
            abi::FD_CLOSED,
            abi::FD_CLOSED,
            abi::FD_CLOSED,
            abi::FD_KERNEL_LOG,
        ],
    );
    if r < 0 {
        println!("sosh: no pude iniciar notifybug tras el crash ({r})");
    } else {
        println!("sosh: crash detectado; notifybug prepara el informe en segundo plano");
    }
}

/// Un pipeline (sin operadores de cadena). `(Some, _)` = salir de la shell.
/// ¿`cmd` lo resuelve la propia shell, sin `spawn`?
fn es_builtin(cmd: &CmdSpec) -> bool {
    match cmd.prog.as_str() {
        // `exit 3` lleva argumento y sigue siendo la salida de la shell.
        "exit" => true,
        "help" | "sosolog" | "history" => cmd.args.is_empty(),
        "cd" | "pwd" | "wifi" | "jobs" | "fg" | "bg" | "export" | "unset" => true,
        // `env` sin argumentos lista; con ellos sería el programa externo.
        "env" => cmd.args.is_empty(),
        _ => false,
    }
}

/// Descriptores de la propia shell que un builtin redirige, con una copia de
/// los originales para devolverlos al salir (también si el builtin falla).
struct RedirGuard {
    /// (descriptor, copia del original)
    guardados: Vec<(u64, u64)>,
}

impl RedirGuard {
    fn guardar(&mut self, slot: u64) -> Result<(), i64> {
        if self.guardados.iter().any(|(s, _)| *s == slot) {
            return Ok(());
        }
        let copia = sys::dup(slot);
        if copia < 0 {
            return Err(copia);
        }
        self.guardados.push((slot, copia as u64));
        Ok(())
    }
}

impl Drop for RedirGuard {
    fn drop(&mut self) {
        for &(slot, copia) in self.guardados.iter().rev() {
            let _ = sys::dup2(copia, slot);
            let _ = sys::close(copia);
        }
    }
}

/// Aplica las redirecciones a los descriptores de la shell, para un builtin.
///
/// Un builtin no pasa por `spawn`: escribe con `println!` en el fd 1 del
/// proceso. Sin esto, `help > f` imprimía en pantalla y no tocaba `f`, y
/// `pwd > f` ni siquiera llegaba a `pwd` (no hay `/bin/pwd`).
///
/// Mismo orden que en un pipeline —primero lo que abre sitio (0, 3, 2, 1) y
/// después las duplicaciones—, así que `1>&2 2>f` significa lo mismo por las
/// dos rutas.
fn aplicar_redirecciones(cmd: &CmdSpec) -> Result<RedirGuard, i64> {
    let mut guard = RedirGuard {
        guardados: Vec::new(),
    };
    for (slot, spec) in [
        (0u64, &cmd.stdin),
        (3, &cmd.log),
        (2, &cmd.stderr),
        (1, &cmd.stdout),
    ] {
        match spec {
            RedirSpec::Tty | RedirSpec::Log | RedirSpec::Dup(_) => {}
            RedirSpec::Closed => {
                guard.guardar(slot)?;
                let _ = sys::close(slot);
            }
            RedirSpec::Path(path, flags) => {
                let fd = sys::open(path, *flags);
                if fd < 0 {
                    return Err(fd);
                }
                let r = guard.guardar(slot).and_then(|_| {
                    let r = sys::dup2(fd as u64, slot);
                    if r < 0 { Err(r) } else { Ok(()) }
                });
                let _ = sys::close(fd as u64);
                r?;
            }
        }
    }
    for (slot, spec) in [(3u64, &cmd.log), (2, &cmd.stderr), (1, &cmd.stdout)] {
        if let RedirSpec::Dup(destino) = spec {
            guard.guardar(slot)?;
            let r = sys::dup2(*destino, slot);
            if r < 0 {
                return Err(r);
            }
        }
    }
    Ok(guard)
}

fn ejecutar_pipeline_o_builtin(cmds: &[CmdSpec], ctx: Option<usize>) -> (Option<u8>, u8) {
    if cmds.len() == 1 && es_builtin(&cmds[0]) {
        // Las redirecciones de un builtin movían antes a `spawn`: `help > f`
        // imprimía en pantalla. Ahora se aplican al propio proceso y el
        // guardia las deshace al volver.
        let _guard = match aplicar_redirecciones(&cmds[0]) {
            Ok(g) => g,
            Err(e) => {
                sosh_msg(ctx, &format!("{}: {}", cmds[0].prog, errno_str(e)));
                return (None, 1);
            }
        };
        return ejecutar_builtin(&cmds[0], ctx);
    }
    (None, ejecutar_pipeline(cmds, ctx))
}

/// Ejecuta un builtin ya con la redirección puesta (la pone quien llama).
fn ejecutar_builtin(cmd: &CmdSpec, ctx: Option<usize>) -> (Option<u8>, u8) {
    match cmd.prog.as_str() {
        "exit" => {
            let code = cmd
                .args
                .first()
                .map(|a| a.parse().unwrap_or(0))
                .unwrap_or(0);
            (Some(code), code)
        }
        "help" => {
            ayuda();
            (None, 0)
        }
        "cd" => {
            let dir = cmd.args.first().map(|s| s.as_str()).unwrap_or("");
            if dir.is_empty() {
                sosh_msg(ctx, "cd: falta directorio");
                return (None, 1);
            }
            let r = sys::chdir(dir);
            if r < 0 {
                sosh_msg(ctx, &format!("cd: {}", errno_str(r)));
                return (None, 1);
            }
            (None, 0)
        }
        "pwd" => {
            let mut buf = [0u8; 256];
            let r = sys::getcwd(&mut buf);
            if r < 0 {
                sosh_msg(ctx, &format!("pwd: {}", errno_str(r)));
                return (None, 1);
            }
            let n = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
            println!("{}", core::str::from_utf8(&buf[..n]).unwrap_or("?"));
            (None, 0)
        }
        "wifi" => {
            ejecutar_wifi(&cmd.args.join(" "));
            (None, 0)
        }
        "sosolog" => {
            ejecutar_sosolog();
            (None, 0)
        }
        "export" => {
            if cmd.args.is_empty() {
                imprimir_entorno();
                return (None, 0);
            }
            let mut code = 0;
            for a in &cmd.args {
                if es_asignacion(a) {
                    fijar_en(entorno(), a);
                } else if !a.contains('=') && es_asignacion(&format!("{a}=")) {
                    // `export NOMBRE`: ya está exportado todo lo que hay.
                } else {
                    sosh_msg(ctx, &format!("export: nombre no válido: {a}"));
                    code = 1;
                }
            }
            (None, code)
        }
        "unset" => {
            for a in &cmd.args {
                entorno().retain(|l| l.split_once('=').map(|(k, _)| k) != Some(a.as_str()));
            }
            (None, 0)
        }
        "env" => {
            imprimir_entorno();
            (None, 0)
        }
        "jobs" => (None, builtin_jobs()),
        "history" => (None, builtin_history()),
        "fg" | "bg" => {
            let arg = cmd.args.first().map(|s| s.as_str()).unwrap_or("");
            (None, builtin_continuar(arg, cmd.prog == "fg", ctx))
        }
        // `es_builtin` ya lo filtró: si se añade uno allí, añadirlo aquí.
        _ => (None, 1),
    }
}

fn wifi_uso() {
    println!("uso: wifi scan | status | setup | connect <ssid> [psk]");
}

struct RedEscaneada {
    ssid: String,
    open: bool,
    rssi: i8,
    channel: u8,
}

fn wifi_adaptador_listo(st: &abi::WifiStatus) -> bool {
    st.flags & abi::WIFI_FLAG_PRESENT != 0 && st.flags & abi::WIFI_FLAG_ALIVE != 0
}

fn ipv4_configurada() -> bool {
    let mut ni = abi::NetInfo::default();
    sys::netinfo(&mut ni) >= 0 && ni.flags & abi::NET_FLAG_CONFIGURED != 0
}

/// En SosoFS v12 la sesión no puede tocar el WiFi: lo hace otra `sosh`, que el
/// kernel admite sólo para esto. `true` si era el caso y ya está hecho.
fn wifi_con_permiso(args: &str) -> bool {
    let mut st = abi::WifiStatus::default();
    if sys::wifi_status(&mut st) != -abi::EPERM {
        return false;
    }
    if let Err(e) = libsoso::permisos::relanzar("/bin/sosh", &["sosh", "--wifi", args], abi::CAP_WIFI) {
        println!("sosh: wifi: {}", errno_str(e));
    }
    true
}

fn wifi_setup_si_hace_falta() {
    let mut st = abi::WifiStatus::default();
    if ipv4_configurada() || wifi_con_permiso("inicio") {
        return;
    }
    if sys::wifi_status(&mut st) < 0 || !wifi_adaptador_listo(&st) {
        return;
    }
    if st.flags & abi::WIFI_FLAG_AUTHORIZED != 0 {
        return;
    }
    wifi_setup_interactivo(false);
}

fn escanear_redes() -> Result<alloc::vec::Vec<RedEscaneada>, i64> {
    let mut bss = [abi::WifiBss::default(); abi::WIFI_SCAN_MAX];
    let r = sys::wifi_scan(&mut bss);
    if r < 0 {
        return Err(r);
    }
    let mut out = alloc::vec::Vec::new();
    for e in &bss[..r as usize] {
        let n = (e.ssid_len as usize).min(abi::WIFI_SSID_MAX);
        let ssid = core::str::from_utf8(&e.ssid[..n]).unwrap_or("").to_string();
        if ssid.is_empty() {
            continue;
        }
        out.push(RedEscaneada {
            ssid,
            open: e.open != 0,
            rssi: e.rssi,
            channel: e.channel,
        });
    }
    Ok(out)
}

fn wifi_setup_interactivo(forzar: bool) {
    let mut st = abi::WifiStatus::default();
    let st_r = sys::wifi_status(&mut st);
    if st_r < 0 {
        println!("sosh: wifi status: {}", errno_str(st_r));
        return;
    }
    if !wifi_adaptador_listo(&st) {
        println!("wifi: adaptador no disponible o firmware sin arrancar");
        return;
    }
    if !forzar && (st.flags & abi::WIFI_FLAG_AUTHORIZED != 0 || ipv4_configurada()) {
        println!("wifi: ya hay enlace IP");
        return;
    }
    println!("wifi: escaneando redes…");
    let redes = match escanear_redes() {
        Ok(v) => v,
        Err(e) => {
            println!("sosh: wifi scan: {}", errno_str(e));
            return;
        }
    };
    if redes.is_empty() {
        println!("wifi: ninguna red visible");
        return;
    }
    for (i, r) in redes.iter().enumerate() {
        let sec = if r.open { "abierta" } else { "WPA" };
        println!(
            "  {}. {} ({} dBm, canal {}, {sec})",
            i + 1,
            r.ssid,
            r.rssi,
            r.channel
        );
    }
    print!("wifi: número de red (Enter para omitir): ");
    let eleccion = match Lector::new().siguiente() {
        Ok(Some(s)) => s,
        Ok(None) => return,
        Err(e) => {
            println!("sosh: tty: {}", errno_str(e));
            return;
        }
    };
    // Enter en línea vacía es Some(""), no None (None es Ctrl-D). El prompt
    // promete que Enter omite.
    if eleccion.trim().is_empty() {
        return;
    }
    let idx = match eleccion.trim().parse::<usize>() {
        Ok(n) if n >= 1 && n <= redes.len() => n - 1,
        _ => {
            println!("wifi: selección inválida");
            return;
        }
    };
    let red = &redes[idx];
    let psk = if red.open {
        None
    } else {
        print!("wifi: contraseña para '{}': ", red.ssid);
        match Lector::new().sin_eco().siguiente() {
            Ok(Some(p)) if !p.trim().is_empty() => Some(p.trim().to_string()),
            Ok(Some(_)) | Ok(None) => {
                println!("wifi: hace falta contraseña");
                return;
            }
            Err(e) => {
                println!("sosh: tty: {}", errno_str(e));
                return;
            }
        }
    };
    let psk_ref = psk.as_deref();
    let r = sys::wifi_connect(&red.ssid, psk_ref);
    if r < 0 {
        println!("sosh: wifi connect: {}", errno_str(r));
    } else {
        println!("wifi: conectado a '{}' (guardado para el próximo arranque)", red.ssid);
    }
}

fn ejecutar_wifi(args: &str) {
    let args = args.trim();
    if args.is_empty() {
        wifi_uso();
        return;
    }
    if wifi_con_permiso(args) {
        return;
    }
    if args == "setup" {
        wifi_setup_interactivo(true);
        return;
    }
    if args == "scan" {
        match escanear_redes() {
            Err(r) => {
                if r == -abi::ENOTSUP {
                    let mut st = abi::WifiStatus::default();
                    if sys::wifi_status(&mut st) >= 0 {
                        if st.flags & abi::WIFI_FLAG_PRESENT == 0 {
                            println!("wifi: no hay adaptador");
                            return;
                        }
                        if st.flags & abi::WIFI_FLAG_ALIVE == 0 {
                            let phase_n = st
                                .phase
                                .iter()
                                .position(|&b| b == 0)
                                .unwrap_or(st.phase.len());
                            let phase =
                                core::str::from_utf8(&st.phase[..phase_n]).unwrap_or("?");
                            println!("wifi: firmware no arrancó (phase={phase})");
                            return;
                        }
                    }
                }
                println!("sosh: wifi scan: {}", errno_str(r));
            }
            Ok(redes) if redes.is_empty() => println!("wifi: ninguna red"),
            Ok(redes) => {
                for r in &redes {
                    let sec = if r.open { "abierta" } else { "WPA" };
                    println!(
                        "  {}: {} dBm, canal {}, {sec}",
                        r.ssid, r.rssi, r.channel
                    );
                }
            }
        }
        return;
    }
    if args == "status" {
        let mut st = abi::WifiStatus::default();
        let r = sys::wifi_status(&mut st);
        if r < 0 {
            println!("sosh: wifi status: {}", errno_str(r));
            return;
        }
        if st.flags & abi::WIFI_FLAG_PRESENT == 0 {
            println!("wifi: no hay adaptador");
            return;
        }
        let phase_n = st
            .phase
            .iter()
            .position(|&b| b == 0)
            .unwrap_or(st.phase.len());
        let phase = core::str::from_utf8(&st.phase[..phase_n]).unwrap_or("?");
        println!(
            "wifi: alive={} asociada={} autorizada={} phase={}",
            st.flags & abi::WIFI_FLAG_ALIVE != 0,
            st.flags & abi::WIFI_FLAG_CONNECTED != 0,
            st.flags & abi::WIFI_FLAG_AUTHORIZED != 0,
            phase
        );
        println!(
            "  mac {:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
            st.mac[0], st.mac[1], st.mac[2], st.mac[3], st.mac[4], st.mac[5]
        );
        return;
    }
    if let Some(rest) = args.strip_prefix("connect") {
        let rest = rest.trim();
        if rest.is_empty() {
            wifi_uso();
            return;
        }
        let (ssid, psk) = match rest.split_once(char::is_whitespace) {
            Some((s, p)) => {
                println!("wifi: aviso: la contraseña en la línea de comandos queda en el log");
                (s, Some(p.trim()))
            }
            None => (rest, None),
        };
        let psk = match psk {
            Some(p) if !p.is_empty() => Some(p.to_string()),
            Some(_) | None => {
                print!("wifi: contraseña para '{ssid}' (Enter = red abierta): ");
                match Lector::new().sin_eco().siguiente() {
                    Ok(Some(p)) if !p.trim().is_empty() => Some(p.trim().to_string()),
                    Ok(Some(_)) | Ok(None) => None,
                    Err(e) => {
                        println!("sosh: tty: {}", errno_str(e));
                        return;
                    }
                }
            }
        };
        let psk_ref = psk.as_deref();
        let r = sys::wifi_connect(ssid, psk_ref);
        if r < 0 {
            println!("sosh: wifi connect: {}", errno_str(r));
        } else {
            println!("wifi: asociado a '{ssid}' (se usará al arrancar)");
        }
        return;
    }
    wifi_uso();
}

fn ejecutar_sosolog() {
    let r = sys::fatlog_flush();
    if r < 0 {
        println!("sosh: sosolog: {}", errno_str(r));
    } else {
        // El kernel vuelca a los destinos que haya: /var/log siempre que sosofs
        // esté montado, y además SOSOLOG.TXT si se arrancó de un live.
        println!("sosh: log volcado (/var/log y, en live, SOSOLOG.TXT)");
    }
}

/// Histórico de órdenes, compartido por todas las sesiones interactivas
/// (consola, SSH, terminales del escritorio). Sólo se **añade** al final:
/// dos sesiones a la vez no se pisan, y al arrancar se recorta si creció.
const HISTORICO: &str = "/var/sosh_historial";
/// Por encima de esto se reescribe con las últimas `MAX_HISTORICO` líneas.
const HISTORICO_MAX_BYTES: usize = 64 * 1024;

fn cargar_historico(lector: &mut Lector) {
    let Ok(datos) = leer_fichero_script(HISTORICO) else {
        return;
    };
    let lineas = libsoso::linea::lineas_de(&datos);
    let desde = lineas.len().saturating_sub(libsoso::linea::MAX_HISTORICO);
    for l in &lineas[desde..] {
        lector.anadir_historico(l);
    }
    if datos.len() > HISTORICO_MAX_BYTES {
        let mut nuevo = Vec::new();
        for l in lector.historico() {
            nuevo.extend_from_slice(l.as_bytes());
            nuevo.push(b'\n');
        }
        let fd = sys::open(HISTORICO, abi::O_WRONLY | abi::O_CREAT | abi::O_TRUNC);
        if fd >= 0 {
            let _ = sys::write_all(fd as u64, &nuevo);
            let _ = sys::close(fd as u64);
        }
    }
}

/// Mejor esfuerzo: si `/var` no se puede escribir, el histórico vive sólo en
/// memoria y no se avisa (no es un fallo de la orden).
fn guardar_en_historico(linea: &str) {
    if linea.trim().is_empty() {
        return;
    }
    let fd = sys::open(HISTORICO, abi::O_WRONLY | abi::O_CREAT | abi::O_APPEND);
    if fd < 0 {
        return;
    }
    let mut buf = Vec::with_capacity(linea.len() + 1);
    buf.extend_from_slice(linea.as_bytes());
    buf.push(b'\n');
    let _ = sys::write_all(fd as u64, &buf);
    let _ = sys::close(fd as u64);
}

fn builtin_history() -> u8 {
    let datos = leer_fichero_script(HISTORICO).unwrap_or_default();
    let lineas = libsoso::linea::lineas_de(&datos);
    let desde = lineas.len().saturating_sub(libsoso::linea::MAX_HISTORICO);
    for (i, l) in lineas[desde..].iter().enumerate() {
        println!("{:5}  {}", desde + i + 1, l);
    }
    0
}

fn ayuda() {
    println!("builtins: exit [código], help, cd, pwd, wifi, ask, voz, sosolog, jobs, fg, bg, history,");
    println!("          export, unset, env");
    println!("edición:  ←/→ mueven el cursor, ↑/↓ recorren el histórico, Inicio/Fin, Supr");
    println!("          Ctrl-A/E inicio/fin, Ctrl-U/K borran hasta inicio/fin, Ctrl-W palabra");
    println!("Ctrl-Z:   para el trabajo en primer plano; `fg [n]` lo reanuda aquí, `bg [n]` detrás");
    println!("sosolog:  persistir el log ahora: /var/log/*.log y, en live, SOSOLOG.TXT");
    println!("wifi:     wifi scan | status | setup | connect <ssid> [psk]");
    println!("ask:      ask <pregunta>  — el texto va literal al modelo");
    println!("          ask             — modo interactivo (Ctrl-D o «salir»; Ctrl-C corta)");
    println!("          /bin/ask-modelo — elegir el modelo que usa ask");
    println!("          log | grep askd  — trazas de carga de ask (fd 3)");
    println!("voz:      voz             — dictar; Enter confirma la línea");
    println!("          voz ask         — prefija «ask » al dictado");
    println!("          F4              — push-to-talk en la línea");
    println!("comandos: ELF de /bin, paquetes en /var/paquetes, o ruta absoluta");
    println!("install:  soso-install  — clonar live a un NVMe (elige disco)");
    println!("          soso-install list | nvme1 --yes | status");
    println!("guion:    sosh /ruta  — una orden por línea; # comentario al inicio");
    println!("cadena:   cmd1 ; cmd2   cmd1 && cmd2   cmd1 || cmd2");
    println!("pipes:    cmd1 | cmd2 | cmd3");
    println!("entorno:  NOMBRE=valor cmd  — sólo para ese comando");
    println!("          export NOMBRE=valor (o NOMBRE=valor solo), unset NOMBRE, env");
    println!("          el servidor de ask lo hereda al arrancar; uno en marcha no cambia");
    println!("redirect: cmd > f, cmd >> f, cmd < f, cmd 2>&1, cmd 3>&-");
    println!(
        "errores:  los mensajes de sosh (y de cd, fg…) van por stderr, así que 2> f los recoge"
    );
    println!("no hay:   & (segundo plano), * y $ (entrecomíllalos)");
    println!("ojo:      ask no admite pipes ni redirecciones, justamente para");
    println!("          que `|` y `>` puedan formar parte de la pregunta");
}

/// Si `line` es `cmd` o empieza por `cmd `, devuelve el resto **sin tocar**
/// (solo se recorta el espacio del final, que sobra siempre).
fn resto_de<'a>(cmd: &str, line: &'a str) -> Option<&'a str> {
    if line == cmd {
        return Some("");
    }
    line.strip_prefix(cmd)
        .filter(|r| r.starts_with(' '))
        .map(|r| r[1..].trim_end())
}

fn parse_sock_addr(s: &str) -> Option<abi::SockAddr> {
    let (host, port) = s.rsplit_once(':')?;
    let port: u16 = port.parse().ok()?;
    let mut oct = [0u8; 4];
    for (i, part) in host.split('.').enumerate() {
        if i >= 4 {
            return None;
        }
        oct[i] = part.parse().ok()?;
    }
    Some(sys::sock_addr(oct[0], oct[1], oct[2], oct[3], port))
}

/// Lanza el demonio. Devuelve el pid, o el errno del spawn.
///
/// Stdio 0–2 a la consola serie: un panic o un `println!` olvidado no se
/// mezcla con la sesión SSH. El diagnóstico de askd va por fd 3 (`logln!`,
/// `spawn_io` ya pone `FD_KERNEL_LOG`): acaba en `log` y
/// `/var/log/aplicaciones.log`, no en el socket ni en `SOSOLOG.TXT`.
fn spawn_askd() -> Result<u64, i64> {
    // Con el entorno de la sesión: `export SOSO_…` llega al modelo la próxima
    // vez que se arranque el servidor (uno ya en marcha conserva el suyo).
    let env = entorno_para(&[]);
    let env: Vec<&str> = env.iter().map(|s| s.as_str()).collect();
    let lanzar = || sys::spawn_io_ex(
        ASKD,
        &[ASKD, "askd"],
        &env,
        abi::FD_SERIAL_TTY,
        abi::FD_SERIAL_TTY,
        abi::FD_SERIAL_TTY,
    );
    // En SosoFS v12 la sesión no puede usar la GPU: se pide para el servidor, y
    // el kernel la concede sólo si es el de esta versión de soso. Un kernel que
    // no conoce la petición la ignora.
    let _ = sys::cap_request(abi::CAP_GPU | abi::CAP_TELEMETRY);
    let mut rc = lanzar();
    if rc == -(abi::EACCES as i64) {
        println!("ask: {ASKD} no es el de esta versión de soso: sin permiso para la GPU, responderá más despacio");
        rc = lanzar();
    }
    if rc < 0 {
        return Err(rc);
    }
    // Fuera del grupo de la shell: Ctrl-C no mata el modelo cargado.
    let _ = sys::setpgid(rc as u64, rc as u64);
    Ok(rc as u64)
}

fn connect_askd() -> Result<u64, i64> {
    let addr = parse_sock_addr(ASK_ADDR).ok_or(-abi::EINVAL)?;
    let fd = sys::tcp_connect(&addr, 5_000);
    if fd < 0 { Err(fd) } else { Ok(fd as u64) }
}

/// `Ok(true)` = respuesta completa; `Ok(false)` = Ctrl-C (EINTR).
fn copiar_respuesta_ask(fd: u64) -> Result<bool, ()> {
    let mut buf = [0u8; 512];
    // EAGAIN = el askd sigue vivo y no ha escrito (carga larga). EOF (n==0)
    // = el par cerró: el kernel lo señala cuando el otro extremo hace close,
    // no hay que inventar un tope de silencios (la carga de un GGUF en USB
    // dura más que cualquier timeout razonable).
    loop {
        let n = sys::read_timeout(fd, &mut buf, 120_000);
        if n == -(abi::EINTR as i64) {
            return Ok(false);
        }
        if n == -(abi::EAGAIN as i64) {
            continue;
        }
        if n <= 0 {
            break;
        }
        let n = n as usize;
        if let Some(i) = buf[..n].iter().position(|&b| b == PROTO_FIN) {
            if i > 0 && sys::write(1, &buf[..i]) == -(abi::EINTR as i64) {
                return Ok(false);
            }
            return Ok(true);
        }
        // Ctrl-C con la shell copiando (en marcha, no bloqueada): el manejador
        // sólo deja el bit, la escritura no vuelve con EINTR.
        if sys::write(1, &buf[..n]) == -(abi::EINTR as i64) || senal::tomar(abi::SIGINT) {
            return Ok(false);
        }
    }
    Ok(true)
}

fn preguntar_via_askd(texto: &str) -> u8 {
    let _ = senal::tomar(abi::SIGINT);
    let fd = match connect_askd() {
        Ok(f) => f,
        Err(e) if e == -(abi::EINTR as i64) => return 130,
        Err(_) => {
            if let Err(e) = spawn_askd() {
                println!("ask: no pude lanzar {ASKD} (errno {e})");
                return 1;
            }
            let mut fd = None;
            let mut ultimo = 0i64;
            for _ in 0..100 {
                let s = sys::sleep_ms(50);
                if s == -(abi::EINTR as i64) {
                    return 130;
                }
                match connect_askd() {
                    Ok(f) => {
                        fd = Some(f);
                        break;
                    }
                    Err(e) if e == -(abi::EINTR as i64) => return 130,
                    Err(e) => ultimo = e,
                }
            }
            match fd {
                Some(f) => f,
                None => {
                    println!(
                        "ask: el servicio no escuchó en {ASK_ADDR} tras 5 s (último errno {ultimo})"
                    );
                    return 1;
                }
            }
        }
    };
    let mut linea = alloc::vec![0u8; LINE_MAX];
    let bytes = texto.as_bytes();
    let n = bytes.len().min(LINE_MAX - 1);
    linea[..n].copy_from_slice(&bytes[..n]);
    linea[n] = b'\n';
    if let Err(e) = sys::write_all(fd, &linea[..=n]) {
        let _ = sys::close(fd);
        if e == -(abi::EINTR as i64) {
            println!("^C");
            return 130;
        }
        println!("ask: error al enviar la pregunta");
        return 1;
    }
    let interrumpido = copiar_respuesta_ask(fd) == Ok(false);
    let _ = sys::close(fd);
    if interrumpido {
        println!("^C");
        130
    } else {
        0
    }
}

fn leer_conf_modelo() -> (String, usize) {
    let mut modelo = String::new();
    let mut max = 128usize;
    let fd = sys::open(CONF, abi::O_RDONLY);
    if fd < 0 {
        return (modelo, max);
    }
    let mut texto = String::new();
    let mut buf = [0u8; 256];
    loop {
        let n = sys::read(fd as u64, &mut buf);
        if n <= 0 {
            break;
        }
        texto.push_str(core::str::from_utf8(&buf[..n as usize]).unwrap_or(""));
    }
    sys::close(fd as u64);
    for linea in texto.lines() {
        let linea = linea.trim();
        if let Some(v) = linea.strip_prefix("modelo=") {
            modelo = v.trim().to_string();
        } else if let Some(v) = linea.strip_prefix("max=") {
            if let Ok(n) = v.trim().parse() {
                max = n;
            }
        }
    }
    (modelo, max)
}

fn modelo_efectivo(conf_modelo: &str) -> Option<String> {
    let fd = sys::open("/models", abi::O_RDONLY);
    if fd < 0 {
        return None;
    }
    let mut disponibles = Vec::new();
    let mut ents = [abi::Dirent::default(); 16];
    loop {
        let n = sys::getdents(fd as u64, &mut ents);
        if n <= 0 {
            break;
        }
        for d in &ents[..n as usize / abi::DIRENT_SIZE] {
            if let Ok(nombre) = core::str::from_utf8(d.name_bytes()) {
                disponibles.push(nombre.to_string());
            }
        }
    }
    sys::close(fd as u64);
    if !conf_modelo.is_empty() && disponibles.iter().any(|m| m == conf_modelo) {
        return Some(conf_modelo.to_string());
    }
    disponibles.into_iter().next()
}

fn hook_ptt() -> Option<String> {
    transcribir_voz(":escucha")
}

fn spawn_vozd() -> Result<u64, i64> {
    // Como con `ask`: el micrófono y la GPU se piden para este lanzamiento.
    let _ = sys::cap_request(abi::CAP_AUDIO | abi::CAP_GPU);
    let lanzar = || sys::spawn_io(
        VOZD,
        "vozd",
        abi::FD_SERIAL_TTY,
        abi::FD_SERIAL_TTY,
        abi::FD_SERIAL_TTY,
    );
    let mut rc = lanzar();
    if rc == -(abi::EACCES as i64) {
        // No es el de esta versión de soso: sin micrófono, pero transcribe WAV.
        rc = lanzar();
    }
    if rc < 0 { Err(rc) } else { Ok(rc as u64) }
}

fn transcribir_voz(cmd: &str) -> Option<String> {
    const VOZ_ADDR: &str = "127.0.0.1:7421";
    let addr = parse_sock_addr(VOZ_ADDR)?;
    for intento in 0..100 {
        let fd = sys::tcp_connect(&addr, if intento == 0 { 2_000 } else { 100 });
        if fd < 0 {
            if intento == 0 {
                let _ = spawn_vozd();
            }
            let _ = sys::sleep_ms(50);
            continue;
        }
        let fd = fd as u64;
        let mut req = cmd.as_bytes().to_vec();
        req.push(b'\n');
        if sys::write_all(fd, &req).is_err() {
            sys::close(fd);
            continue;
        }
        let mut out = Vec::new();
        let mut buf = [0u8; 256];
        loop {
            let n = sys::read_timeout(fd, &mut buf, 120_000);
            if n <= 0 {
                break;
            }
            for &b in &buf[..n as usize] {
                if b == PROTO_FIN {
                    sys::close(fd);
                    return String::from_utf8(out).ok();
                }
                out.push(b);
            }
        }
        sys::close(fd);
    }
    None
}

fn ejecutar_voz(texto: &str) -> Option<u8> {
    let (prefijo, resto_ask) = if let Some(rest) = resto_de("ask", texto) {
        if rest.is_empty() {
            ("ask ", false)
        } else {
            // voz ask <extra>: el dictado se concatena tras «ask <extra>»
            match transcribir_voz(":escucha") {
                Some(t) => {
                    let linea = format!("ask {rest}{t}");
                    return ejecutar(&linea, None).0;
                }
                None => {
                    println!("voz: error de transcripción");
                    return None;
                }
            }
        }
    } else if texto.is_empty() {
        ("", false)
    } else {
        (texto, false)
    };
    let _ = resto_ask;
    match transcribir_voz(":escucha") {
        Some(t) => {
            let linea = format!("{prefijo}{t}");
            print!("{PROMPT}");
            let mut lector = Lector::new().con_texto_inicial(&linea);
            match lector.siguiente() {
                Ok(Some(cmd)) => ejecutar(&cmd, None).0,
                Ok(None) => Some(0),
                Err(e) => {
                    println!("sosh: tty: {}", errno_str(e));
                    Some(1)
                }
            }
        }
        None => {
            println!("voz: error de transcripción");
            None
        }
    }
}

fn repl_ask() -> Option<u8> {
    let (conf_modelo, max) = leer_conf_modelo();
    let Some(modelo) = modelo_efectivo(&conf_modelo) else {
        println!("ask: no hay ningún modelo en /models");
        return None;
    };
    println!("ask: modelo {modelo}, máx {max} tokens");
    println!("ask: escribe la pregunta; «salir» o Ctrl-D para terminar; Ctrl-C corta la respuesta");
    let mut lector = Lector::new();
    loop {
        print!("?> ");
        let linea = match lector.siguiente() {
            Ok(Some(l)) => l,
            // `None` = seguir en sosh. `Some` cierra la shell, e init con
            // código 0 apaga userspace («shell cerrada») y deja el teclado
            // sin prompt.
            Ok(None) => return None,
            Err(e) => {
                println!("sosh: tty: {}", errno_str(e));
                return Some(1);
            }
        };
        let texto = linea.trim();
        if texto.is_empty() {
            continue;
        }
        if texto == "salir" || texto == "exit" {
            return None;
        }
        if let Some(t) = resto_de(":eco", texto) {
            println!("{t}");
            continue;
        }
        // Ctrl-C o un fallo de la pregunta vuelven a `?>`. `Some` aquí
        // cerraría sosh.
        let _ = preguntar_via_askd(texto);
        println!();
    }
}

/// Cliente TCP del askd global; `:eco` va local sin demonio.
fn ejecutar_ask(texto: &str) -> Option<u8> {
    if let Some(t) = resto_de(":eco", texto) {
        println!("{t}");
        return None;
    }
    if texto.is_empty() {
        return repl_ask();
    }
    // Un `ask` que falla NO mata la shell: `Some(_)` aquí es «sal del bucle», y
    // devolver el código del comando hacía que init relanzara sosh en cada
    // pregunta fallida — en placa sin red se veía «sosh murió con código 1»
    // detrás de cada intento (2026-08-31).
    let _ = preguntar_via_askd(texto);
    None
}

/// Ejecuta una línea. `(Some(código), _)` = salir de la shell; el segundo valor
/// es el código del último paso (para guiones y encadenado).
fn ejecutar(line: &str, ctx: Option<usize>) -> (Option<u8>, u8) {
    let line = line.trim();
    if line.is_empty() {
        return (None, 0);
    }

    // `ask` va antes que el tokenizador a propósito: el resto de la línea es
    // texto para el modelo, no una expresión de la shell. Si pasara por
    // `tokenize`, un `¿2 > 1?` se leería como redirección a un fichero `1?` y
    // las comillas quedarían dentro de las palabras.
    if let Some(texto) = resto_de("ask", line) {
        return (ejecutar_ask(texto), 0);
    }
    if let Some(texto) = resto_de("voz", line) {
        return (ejecutar_voz(texto), 0);
    }

    let tokens = match tokenize(line) {
        Ok(t) => t,
        Err(msg) => {
            sosh_msg(ctx, msg);
            return (None, 1);
        }
    };
    let tokens = match expandir_comodines(tokens) {
        Ok(t) => t,
        Err(msg) => {
            sosh_msg(ctx, &msg);
            return (None, 1);
        }
    };
    let chain = match split_chain(&tokens) {
        Ok(c) => c,
        Err(msg) => {
            sosh_msg(ctx, msg);
            return (None, 1);
        }
    };
    if chain.is_empty() {
        return (None, 0);
    }

    let mut status = 0u8;
    for (link, seg_tokens) in chain {
        let run = match link {
            ChainLink::Always => true,
            ChainLink::And => status == 0,
            ChainLink::Or => status != 0,
        };
        if !run {
            continue;
        }
        let cmds = match parse(&seg_tokens) {
            Ok(c) => c,
            Err(msg) => {
                sosh_msg(ctx, msg);
                status = 1;
                continue;
            }
        };
        let (exit_shell, code) = ejecutar_pipeline_o_builtin(&cmds, ctx);
        status = code;
        if let Some(c) = exit_shell {
            return (Some(c), status);
        }
    }
    (None, status)
}
