//! El cliente contra servidores de verdad: el de la biblioteca que usa el
//! kernel, con sus mismas reglas, y OpenSSH si está instalado.

use soso_ssh_core::claves::{cable, Identidad, ED25519, MLDSA65};
use soso_ssh_core::sesion::{Fallo, Sesion, Usuario};
use sunset::{ChanData, Event, Runner, ServEvent, Server, SignKey};

#[derive(Default)]
struct Pruebas { desconfiado: bool, contrasenas: Vec<&'static str>, preguntas: u32 }

impl Usuario for Pruebas {
    fn fiarse(&mut self, _: &str, _: &[u8]) -> bool { self.preguntas += 1; !self.desconfiado }
    fn contrasena(&mut self, _: u32) -> Option<String> { self.contrasenas.pop().map(Into::into) }
    fn aviso(&mut self, _: &str) {}
}

/// Hace lo mismo que `kernel/src/net/ssh.rs`: sólo claves, y una orden que
/// devuelve lo que le llega y sale con 7.
struct Servidor {
    runner: Runner<'static, Server>,
    claves: Vec<SignKey>,
    autorizadas: Vec<Vec<u8>>,
    contrasena: Option<&'static str>,
    lanza: bool,
    canal: Option<sunset::ChanHandle>,
    orden: Option<String>,
    pty: bool,
    pendiente: Vec<u8>,
    recibido: usize,
    fin: bool,
    acabado: bool,
}

impl Servidor {
    fn nuevo(claves: Vec<SignKey>, autorizadas: Vec<Vec<u8>>) -> Self {
        Self { runner: Runner::new_server_owned(), claves, autorizadas, contrasena: None, lanza: true, canal: None,
            orden: None, pty: false, pendiente: vec![], recibido: 0, fin: false, acabado: false }
    }

    fn avanzar(&mut self) -> sunset::Result<()> {
        loop {
            match self.runner.progress()? {
                Event::None => break,
                Event::Serv(ServEvent::Hostkeys(h)) => h.hostkeys(&self.claves.iter().collect::<Vec<_>>())?,
                Event::Serv(ServEvent::FirstAuth(mut a)) => { a.set_auth_methods(self.contrasena.is_some(), true)?; a.reject()?; }
                Event::Serv(ServEvent::PasswordAuth(a)) =>
                    if Some(a.password()?) == self.contrasena { a.allow()? } else { a.reject()? },
                Event::Serv(ServEvent::PubkeyAuth(a)) => {
                    let k = cable(&a.pubkey()?).unwrap();
                    if self.autorizadas.contains(&k) { a.allow()? } else { a.reject()? }
                }
                Event::Serv(ServEvent::OpenSession(o)) => self.canal = Some(o.accept()?),
                Event::Serv(ServEvent::SessionPty(p)) => { p.succeed()?; self.pty = true; }
                Event::Serv(ServEvent::SessionExec(r)) if self.lanza => {
                    self.orden = Some(r.command()?.into());
                    r.succeed()?;
                }
                Event::Serv(ServEvent::SessionExec(r)) => r.fail()?,
                Event::Serv(ServEvent::SessionShell(r)) => { self.orden = Some(String::new()); r.succeed()?; }
                Event::Serv(ServEvent::Defunct) => break,
                _ => {}
            }
        }
        let Some(c) = &self.canal else { return Ok(()) };
        if self.orden.is_none() { return Ok(()); }
        let mut buf = [0; 5000];
        match self.runner.read_channel(c, ChanData::Normal, &mut buf) {
            Ok(n) => { self.recibido += n; self.pendiente.extend_from_slice(&buf[..n]); }
            Err(sunset::Error::ChannelEOF) => self.fin = true,
            Err(e) => return Err(e),
        }
        let n = self.runner.write_channel_ready(c, ChanData::Normal)?.unwrap_or(0).min(self.pendiente.len());
        if n > 0 {
            let n = self.runner.write_channel(c, ChanData::Normal, &self.pendiente[..n])?;
            self.pendiente.drain(..n);
        }
        if self.fin && self.pendiente.is_empty() {
            let c = self.canal.take().unwrap();
            if self.orden.as_deref() != Some("") { self.runner.exit_status(&c, 7)?; }
            self.runner.channel_done(c)?;
            self.acabado = true;
        }
        Ok(())
    }
}

/// Mueve datos entre los dos hasta que el cliente acabe. La red va a trozos
/// raros para que ningún paquete llegue entero.
fn hablar(s: &mut Sesion, sv: &mut Servidor, u: &mut Pruebas, mut entrada: &[u8]) -> Result<(u8, Vec<u8>), Fallo> {
    let mut salida = vec![];
    let mut buf = [0; 3000];
    let (mut ida, mut vuelta) = (vec![], vec![]);
    let mut fin = false;
    for _ in 0..2_000_000 {
        s.avanzar(u)?;
        while let Some((n, false)) = s.leer(&mut buf)? { salida.extend_from_slice(&buf[..n]); }
        if let Some(r) = s.terminada() { return r.map(|c| (c, salida)); }
        if s.lanzada() && !fin {
            let n = s.cabe().min(entrada.len());
            if n > 0 { let n = s.escribir(&entrada[..n])?; entrada = &entrada[n..]; }
            if entrada.is_empty() { s.fin_de_entrada()?; s.fin_de_entrada()?; fin = true; }
        }
        let n = s.por_mandar().len().min(701);
        ida.extend_from_slice(&s.por_mandar()[..n]);
        s.mandados(n);
        let n = sv.runner.input(&ida).unwrap();
        ida.drain(..n);
        sv.avanzar().unwrap();
        let n = sv.runner.output_buf().len().min(977);
        vuelta.extend_from_slice(&sv.runner.output_buf()[..n]);
        sv.runner.consume_output(n);
        let n = s.llega(&vuelta)?;
        vuelta.drain(..n);
        // Como el kernel: el final es cerrar la conexión.
        if sv.acabado && vuelta.is_empty() && sv.runner.output_buf().is_empty() { s.red_cerrada(); }
    }
    panic!("no acaba: lanzada {} cabe {} recibido {} fin {}/{} orden {:?} canal {} salida {}", s.lanzada(), s.cabe(), sv.recibido, fin, sv.fin, sv.orden, sv.canal.is_some(), salida.len());
}

fn servidor_soso() -> Vec<SignKey> {
    // El orden de `hostkeys(&[key_ed, key_pq])` del kernel.
    let mut k = Identidad::nueva(&[9; 64]).claves();
    k.reverse();
    k
}

fn id() -> Identidad { Identidad::nueva(&[3; 64]) }

#[test]
fn soso_con_soso_es_postcuantico_en_los_dos_sentidos() {
    let mut sv = Servidor::nuevo(servidor_soso(), vec![id().publicas()[0].cable()]);
    let mut s = Sesion::nueva("ana", id().claves(), Some("eco".into()), None);
    let mut u = Pruebas::default();
    let datos: Vec<u8> = (0..400_000u32).map(|i| (i * 7 % 251) as u8).collect();
    let (codigo, salida) = hablar(&mut s, &mut sv, &mut u, &datos).unwrap();
    assert_eq!((codigo, salida == datos, sv.recibido), (7, true, datos.len()));
    assert_eq!((sv.orden.as_deref(), sv.pty, u.preguntas), (Some("eco"), false, 1));
    assert_eq!(s.entrada_con(), Some(MLDSA65));
    let (tipo, clave) = s.servidor().unwrap();
    assert_eq!((tipo, clave), (MLDSA65, &Identidad::nueva(&[9; 64]).publicas()[0].cable()[..]));
}

#[test]
fn si_solo_conoce_la_clasica_entra_con_ella() {
    let mut sv = Servidor::nuevo(servidor_soso(), vec![id().publicas()[1].cable()]);
    let mut s = Sesion::nueva("ana", id().claves(), None, Some((100, 30)));
    // Una shell que se cierra sin código es un 0.
    assert_eq!(hablar(&mut s, &mut sv, &mut Pruebas::default(), b"hola\n").unwrap(), (0, b"hola\n".to_vec()));
    assert_eq!((s.entrada_con(), sv.pty), (Some(ED25519), true));
}

#[test]
fn negativas() {
    let nuevo = |autorizadas| Servidor::nuevo(servidor_soso(), autorizadas);
    let sesion = || Sesion::nueva("ana", id().claves(), Some("x".into()), None);
    let dentro = || vec![id().publicas()[0].cable()];

    // No fiarse corta antes de enseñar usuario o claves.
    let mut s = sesion();
    let r = hablar(&mut s, &mut nuevo(dentro()), &mut Pruebas { desconfiado: true, ..Default::default() }, b"");
    assert!(matches!(r, Err(Fallo::ServidorRechazado)), "{r:?}");
    assert!(s.servidor().is_none() && s.entrada_con().is_none());

    // Sin clave autorizada no se pide una contraseña que el servidor no admite.
    let mut u = Pruebas { contrasenas: vec!["x"], ..Default::default() };
    let r = hablar(&mut sesion(), &mut nuevo(vec![]), &mut u, b"");
    assert!(matches!(r, Err(Fallo::SinAcceso)) && u.contrasenas.len() == 1, "{r:?}");

    // Que cuelguen antes de entrar no es una salida limpia.
    let mut sv = nuevo(dentro());
    sv.acabado = true;
    let r = hablar(&mut sesion(), &mut sv, &mut Pruebas::default(), b"");
    assert!(matches!(r, Err(Fallo::Cortada)), "{r:?}");

    // Orden rechazada: se dice, no se espera para siempre.
    let mut sv = nuevo(dentro());
    sv.lanza = false;
    let r = hablar(&mut sesion(), &mut sv, &mut Pruebas::default(), b"");
    assert!(matches!(r, Err(Fallo::OrdenRechazada)), "{r:?}");
}

#[test]
fn contrasena() {
    let intento = |c: Vec<&'static str>| {
        let mut sv = Servidor::nuevo(servidor_soso(), vec![]);
        sv.contrasena = Some("buena");
        let mut s = Sesion::nueva("ana", vec![], Some("x".into()), None);
        hablar(&mut s, &mut sv, &mut Pruebas { contrasenas: c, ..Default::default() }, b"").map(|r| r.0)
    };
    assert_eq!(intento(vec!["buena", "mala", "mala"]).unwrap(), 7);
    assert!(matches!(intento(vec!["buena", "mala", "mala", "mala"]), Err(Fallo::SinAcceso)));
    assert!(matches!(intento(vec![]), Err(Fallo::SinAcceso)));
}

/// Un servidor que enseña la clave de otro no puede firmar con ella. La
/// respuesta se altera en el cable, que es donde estaría el atacante.
#[test]
fn una_firma_que_no_es_suya_no_vale() {
    let otra = Identidad::nueva(&[8; 64]).publicas()[0].cruda.clone();
    let cruda = Identidad::nueva(&[9; 64]).publicas()[0].cruda.clone();
    let mut sv = Servidor::nuevo(servidor_soso(), vec![]);
    let mut s = Sesion::nueva("ana", id().claves(), None, None);
    let mut u = Pruebas::default();
    let (mut ida, mut vuelta) = (vec![], vec![]);
    let r = (0..200).find_map(|_| {
        if let Err(e) = s.avanzar(&mut u) { return Some(e); }
        ida.extend_from_slice(s.por_mandar());
        s.mandados(usize::MAX);
        let n = sv.runner.input(&ida).unwrap();
        ida.drain(..n);
        sv.avanzar().unwrap();
        vuelta.extend_from_slice(sv.runner.output_buf());
        sv.runner.consume_output(usize::MAX);
        if let Some(p) = vuelta.windows(cruda.len()).position(|w| w == cruda) { vuelta[p..p + cruda.len()].copy_from_slice(&otra); }
        let n = s.llega(&vuelta).unwrap();
        vuelta.drain(..n);
        None
    });
    assert!(matches!(r, Some(Fallo::FirmaFalsa)), "{r:?}");
    assert!(u.preguntas == 1 && s.servidor().is_none(), "no se puede apuntar una clave sin comprobar");
}

/// Contra OpenSSH, por un puerto local. Se salta si no hay `sshd`.
#[test]
fn openssh() {
    use std::io::{Read, Write};
    use std::process::{Command, Stdio};
    if !std::path::Path::new("/usr/sbin/sshd").exists() { eprintln!("SALTADA: no hay sshd"); return; }
    let dir = std::env::temp_dir().join(format!("soso-ssh-core-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let d = dir.display();
    assert!(Command::new("ssh-keygen").args(["-q", "-t", "ed25519", "-N", "", "-f"]).arg(dir.join("host")).status().unwrap().success());
    std::fs::write(dir.join("aut"), id().publicas()[1].linea() + "\n").unwrap();
    let puerto = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    std::fs::write(dir.join("conf"), format!("Port {puerto}\nListenAddress 127.0.0.1\nHostKey {d}/host\nPidFile none\n\
        AuthorizedKeysFile {d}/aut\nStrictModes no\nUsePAM no\nPasswordAuthentication no\n")).unwrap();
    let mut sshd = Command::new("/usr/sbin/sshd").arg("-D").arg("-e").arg("-f").arg(dir.join("conf"))
        .stderr(Stdio::null()).spawn().unwrap();
    let usuario = String::from_utf8(Command::new("id").arg("-un").output().unwrap().stdout).unwrap();
    let probar = |orden: &str, entrada: &[u8]| -> Result<(u8, Vec<u8>, Vec<u8>), String> {
        let mut red = (0..50).find_map(|_| std::net::TcpStream::connect(("127.0.0.1", puerto)).ok()
            .or_else(|| { std::thread::sleep(std::time::Duration::from_millis(100)); None })).ok_or("no arranca")?;
        red.set_read_timeout(Some(std::time::Duration::from_millis(20))).unwrap();
        let mut s = Sesion::nueva(usuario.trim(), id().claves(), Some(orden.into()), None);
        let (mut out, mut err, mut buf, mut entrada, mut fin) = (vec![], vec![], vec![0; 40_000], entrada, false);
        let limite = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while std::time::Instant::now() < limite {
            s.avanzar(&mut Pruebas::default()).map_err(|e| e.to_string())?;
            while let Some((n, e)) = s.leer(&mut buf).map_err(|e| e.to_string())? { if e { &mut err } else { &mut out }.extend_from_slice(&buf[..n]); s.avanzar(&mut Pruebas::default()).map_err(|e| e.to_string())?; }
            if let Some(r) = s.terminada() { return r.map(|c| (c, out, err)).map_err(|e| e.to_string()); }
            let n = s.cabe().min(entrada.len());
            if n > 0 { let n = s.escribir(&entrada[..n]).map_err(|e| e.to_string())?; entrada = &entrada[n..]; }
            if entrada.is_empty() && s.lanzada() && !fin { s.fin_de_entrada().map_err(|e| e.to_string())?; fin = true; }
            let sale = s.por_mandar().to_vec();
            red.write_all(&sale).map_err(|e| e.to_string())?;
            s.mandados(sale.len());
            if !sale.is_empty() && !entrada.is_empty() { continue; }
            match red.read(&mut buf) {
                Ok(0) => s.red_cerrada(),
                Ok(n) => { let mut d = &buf[..n]; let mut tmp = vec![0; 40_000]; while !d.is_empty() {
                    let k = s.llega(d).map_err(|e| e.to_string())?; d = &d[k..];
                    s.avanzar(&mut Pruebas::default()).map_err(|e| e.to_string())?;
                    while let Some((n, e)) = s.leer(&mut tmp).map_err(|e| e.to_string())? { if e { &mut err } else { &mut out }.extend_from_slice(&tmp[..n]); }
                    if k == 0 { let sale = s.por_mandar().to_vec(); red.write_all(&sale).map_err(|e| e.to_string())?; s.mandados(sale.len()); }
                } }
                Err(_) => {}
            }
        }
        Err("no acaba".into())
    };
    let datos: Vec<u8> = (0..3_000_000u32).map(|i| (i * 31 % 253) as u8).collect();
    let r1 = probar("cat; echo aviso >&2; exit 5", &datos);
    let r2 = probar("head -c 5000000 /dev/zero", b"");
    let _ = sshd.kill();
    let _ = sshd.wait();
    let _ = std::fs::remove_dir_all(&dir);
    let (c, out, err) = r1.unwrap();
    assert_eq!((c, out == datos, String::from_utf8_lossy(&err).ends_with("aviso\n")), (5, true, true));
    let (c, out, _) = r2.unwrap();
    assert_eq!((c, out.len()), (0, 5_000_000));
}
