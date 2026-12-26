//! Una sesión con un servidor: entrar, lanzar algo y mover datos.
//!
//! No toca la red ni la terminal. Quien la usa le da lo que llega
//! ([`Sesion::llega`]), manda lo que hay que mandar ([`Sesion::por_mandar`]) y
//! llama a [`Sesion::avanzar`] después de cada cosa.

use alloc::string::String;
use alloc::vec::Vec;
use core::fmt;
use sunset::{ChanData, ChanHandle, CliEvent, CliSessionExit, Client, Event, Pty, Runner, SessionCommand, SignKey};

const INTENTOS_DE_CONTRASENA: u32 = 3;

/// Lo que hay que preguntarle a quien está delante.
pub trait Usuario {
    /// ¿Es de fiar esta clave? Su firma aún no se ha comprobado: para
    /// apuntarla hay que esperar a [`Sesion::servidor`].
    fn fiarse(&mut self, tipo: &str, cable: &[u8]) -> bool;
    fn contrasena(&mut self, intento: u32) -> Option<String>;
    fn aviso(&mut self, texto: &str);
}

#[derive(Debug)]
pub enum Fallo {
    /// El usuario no se fió, o el servidor cambió de clave a mitad de sesión.
    ServidorRechazado,
    /// La firma no es de la clave que enseña.
    FirmaFalsa,
    SinAcceso,
    /// El servidor no quiso abrir la sesión o lanzar la orden.
    OrdenRechazada,
    Cortada,
    /// No hay ningún algoritmo en común.
    SinAlgoritmos(&'static str),
    Protocolo(sunset::Error),
}

impl fmt::Display for Fallo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ServidorRechazado => write!(f, "no me fío de la clave del servidor"),
            Self::FirmaFalsa => write!(f, "la firma del servidor no es de la clave que enseña"),
            Self::SinAcceso => write!(f, "el servidor no me deja entrar con ninguna clave"),
            Self::OrdenRechazada => write!(f, "el servidor no quiso lanzar la orden"),
            Self::Cortada => write!(f, "se cortó la conexión"),
            Self::SinAlgoritmos(q) => write!(f, "el servidor y yo no tenemos ningún algoritmo en común ({q})"),
            Self::Protocolo(e) => write!(f, "error de protocolo: {e:?}"),
        }
    }
}

impl From<sunset::Error> for Fallo {
    fn from(e: sunset::Error) -> Self {
        match e {
            sunset::Error::BadSig => Self::FirmaFalsa,
            sunset::Error::NoAuthMethods => Self::SinAcceso,
            sunset::Error::AlgoNoMatch { algo } => Self::SinAlgoritmos(algo),
            sunset::Error::ChannelEOF | sunset::Error::SessionEOF => Self::Cortada,
            e => Self::Protocolo(e),
        }
    }
}

pub struct Sesion {
    runner: Runner<'static, Client>,
    canal: Option<ChanHandle>,
    lanzada: bool,
    usuario: String,
    /// Por ofrecer, la próxima al final.
    claves: Vec<SignKey>,
    orden: Option<String>,
    terminal: Option<(u32, u32)>,
    contrasenas: u32,
    servidor: Option<(String, Vec<u8>)>,
    firma_comprobada: bool,
    entrada_con: &'static str,
    dentro: bool,
    codigo: Option<u8>,
}

impl Sesion {
    /// `terminal`: columnas y filas, si se quiere una. `orden`: `None` = shell.
    pub fn nueva(usuario: &str, mut claves: Vec<SignKey>, orden: Option<String>, terminal: Option<(u32, u32)>) -> Self {
        claves.reverse();
        Self {
            runner: Runner::new_client_owned(), canal: None, lanzada: false, usuario: usuario.into(),
            claves, orden, terminal, contrasenas: 0, servidor: None, firma_comprobada: false,
            entrada_con: "", dentro: false, codigo: None,
        }
    }

    /// Atiende lo que haya llegado, hasta que no quede nada que hacer.
    pub fn avanzar(&mut self, quien: &mut dyn Usuario) -> Result<(), Fallo> {
        loop {
            let mut abrir = false;
            match self.runner.progress()? {
                Event::None => break,
                Event::Cli(CliEvent::Defunct) if self.lanzada => break,
                Event::Cli(CliEvent::Defunct) => return Err(Fallo::Cortada),
                Event::Cli(CliEvent::Hostkey(h)) => {
                    let clave = h.hostkey()?;
                    let tipo = String::from(clave.algorithm_name().unwrap_or("?"));
                    let cable = crate::claves::cable(&clave).ok_or(Fallo::ServidorRechazado)?;
                    // Al renovar las claves de sesión vuelve a presentarse: tiene que ser el mismo.
                    let vale = match &self.servidor {
                        Some((_, antes)) => *antes == cable,
                        None => quien.fiarse(&tipo, &cable),
                    };
                    if !vale { return Err(Fallo::ServidorRechazado); }
                    h.accept()?;
                    self.servidor = Some((tipo, cable));
                }
                Event::Cli(CliEvent::Username(u)) => {
                    // Sólo se llega aquí con la firma del servidor comprobada.
                    self.firma_comprobada = true;
                    u.username(&self.usuario)?;
                }
                Event::Cli(CliEvent::Pubkey(p)) => match self.claves.pop() {
                    Some(k) => {
                        self.entrada_con = k.pubkey().algorithm_name().map_or("?", |n|
                            if n == crate::claves::MLDSA65 { crate::claves::MLDSA65 } else { crate::claves::ED25519 });
                        p.pubkey(k)?;
                    }
                    None => p.skip()?,
                },
                Event::Cli(CliEvent::Password(p)) => {
                    self.contrasenas += 1;
                    self.entrada_con = "contraseña";
                    let c = (self.contrasenas <= INTENTOS_DE_CONTRASENA)
                        .then(|| quien.contrasena(self.contrasenas)).flatten();
                    match c {
                        Some(c) => p.password(c)?,
                        None => return Err(Fallo::SinAcceso),
                    }
                }
                Event::Cli(CliEvent::Banner(b)) => if let Ok(t) = b.banner() { quien.aviso(t) },
                Event::Cli(CliEvent::Authenticated) => { self.dentro = true; abrir = true; }
                Event::Cli(CliEvent::SessionOpened(mut s)) => {
                    if let Some((cols, rows)) = self.terminal {
                        s.pty(Pty {
                            term: "xterm".try_into().unwrap_or_default(),
                            cols, rows, width: 0, height: 0, modes: Default::default(),
                        })?;
                    }
                    s.cmd(&self.orden.as_deref().map_or(SessionCommand::Shell, SessionCommand::Exec))?;
                    self.lanzada = true;
                }
                Event::Cli(CliEvent::SessionExit(e)) => self.codigo = Some(match e {
                    CliSessionExit::Status(n) => u8::try_from(n).unwrap_or(255),
                    CliSessionExit::Signal(_) => 255,
                }),
                _ => {}
            }
            if abrir { self.canal = Some(self.runner.open_client_session()?); }
        }
        if self.canal.as_ref().is_some_and(|c| self.runner.is_channel_rejected(c)) { return Err(Fallo::OrdenRechazada); }
        Ok(())
    }

    /// Bytes de la red. Devuelve cuántos ha cogido: puede que ahora no quepan.
    pub fn llega(&mut self, datos: &[u8]) -> Result<usize, Fallo> { Ok(self.runner.input(datos)?) }

    /// ¿Tiene sentido leer de la red ahora?
    pub fn cabe_de_la_red(&self) -> bool { self.runner.is_input_ready() }

    /// El otro lado cerró la conexión.
    pub fn red_cerrada(&mut self) { self.runner.close_input(); }

    pub fn por_mandar(&mut self) -> &[u8] { self.runner.output_buf() }

    pub fn mandados(&mut self, n: usize) { self.runner.consume_output(n); }

    /// Salida del programa: cuántos bytes, y si son de la salida de error.
    pub fn leer(&mut self, buf: &mut [u8]) -> Result<Option<(usize, bool)>, Fallo> {
        let Some(c) = &self.canal else { return Ok(None) };
        if self.runner.read_channel_ready().is_none() { return Ok(None); }
        let (n, tipo) = self.runner.read_channel_either(c, buf)?;
        Ok((n > 0).then_some((n, matches!(tipo, ChanData::Stderr))))
    }

    /// Cuántos bytes de entrada admite ahora mismo.
    pub fn cabe(&self) -> usize {
        match &self.canal {
            Some(c) if self.lanzada => self.runner.write_channel_ready(c, ChanData::Normal).ok().flatten().unwrap_or(0),
            _ => 0,
        }
    }

    /// Entrada del programa; `datos` no debe pasar de [`Self::cabe`].
    pub fn escribir(&mut self, datos: &[u8]) -> Result<usize, Fallo> {
        let Some(c) = &self.canal else { return Ok(0) };
        Ok(self.runner.write_channel(c, ChanData::Normal, datos)?)
    }

    pub fn fin_de_entrada(&mut self) -> Result<(), Fallo> {
        if let Some(c) = &self.canal { self.runner.channel_eof(c)?; }
        Ok(())
    }

    pub fn tamano(&mut self, cols: u32, rows: u32) -> Result<(), Fallo> {
        if let (Some(c), true, true) = (&self.canal, self.lanzada, self.terminal.is_some()) {
            self.runner.term_window_change(c, &sunset::packets::WinChange { cols, rows, width: 0, height: 0 })?;
        }
        Ok(())
    }

    /// Tipo y clave del servidor, sólo cuando ya ha demostrado que es suya.
    pub fn servidor(&self) -> Option<(&str, &[u8])> {
        self.servidor.as_ref().filter(|_| self.firma_comprobada).map(|(t, c)| (t.as_str(), c.as_slice()))
    }

    /// Con qué se entró, una vez dentro.
    pub fn entrada_con(&self) -> Option<&'static str> { self.dentro.then_some(self.entrada_con) }

    /// Está lista para mandar entrada al programa.
    pub fn lanzada(&self) -> bool { self.lanzada }

    /// El código de salida, cuando ya no puede llegar nada más. El servidor de
    /// soso acaba cerrando la conexión sin cerrar antes el canal, y de una
    /// shell no dice el código: eso cuenta como 0. Una orden sin código, no.
    pub fn terminada(&self) -> Option<Result<u8, Fallo>> {
        if self.runner.read_channel_ready().is_some() { return None; }
        let c = self.canal.as_ref()?;
        if !self.runner.is_channel_closed(c) { return None; }
        Some(match self.codigo {
            Some(n) => Ok(n),
            None if self.orden.is_none() => Ok(0),
            None => Err(Fallo::Cortada),
        })
    }
}
