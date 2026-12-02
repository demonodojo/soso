//! Prueba de `std::net` en soso. Uso: `std-net [HOST:PUERTO_HTTP]`.
//! Cada caso imprime `ok <caso>` o `FALLO <caso>: <motivo>`; sale con 1 si
//! alguno falla.

use std::io::{ErrorKind, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::time::{Duration, Instant};

type R = Result<(), String>;

fn e<T: std::fmt::Debug>(x: T) -> String {
    format!("{x:?}")
}

fn loopback() -> R {
    let l = TcpListener::bind("127.0.0.1:0").map_err(e)?;
    let dir = l.local_addr().map_err(e)?;
    if dir.port() == 0 || dir.ip() != Ipv4Addr::LOCALHOST {
        return Err(format!("local_addr del listener: {dir}"));
    }
    let mut c = TcpStream::connect(dir).map_err(e)?;
    let (mut s, remota) = l.accept().map_err(e)?;
    let c_local = c.local_addr().map_err(e)?;
    if remota != c_local {
        return Err(format!("accept dice {remota}, el cliente es {c_local}"));
    }
    if c.peer_addr().map_err(e)? != dir {
        return Err(format!("peer del cliente {:?} ≠ {dir}", c.peer_addr()));
    }
    c.write_all(b"hola soso").map_err(e)?;
    let mut b = [0u8; 9];
    s.read_exact(&mut b).map_err(e)?;
    if &b != b"hola soso" {
        return Err(format!("servidor leyó {:?}", String::from_utf8_lossy(&b)));
    }
    // Un bloque que llena casi todo el búfer loopback (64 KiB): en un solo
    // hilo, más que eso bloquearía la escritura sin nadie leyendo.
    let grande: Vec<u8> = (0..48_000u32).map(|i| (i % 251) as u8).collect();
    s.write_all(&grande).map_err(e)?;
    drop(s);
    let mut recibido = Vec::new();
    c.read_to_end(&mut recibido).map_err(e)?;
    if recibido != grande {
        return Err(format!("recibidos {} bytes, esperaba {}", recibido.len(), grande.len()));
    }
    Ok(())
}

fn plazo_lectura() -> R {
    let l = TcpListener::bind("127.0.0.1:0").map_err(e)?;
    let mut c = TcpStream::connect(l.local_addr().map_err(e)?).map_err(e)?;
    let (_s, _) = l.accept().map_err(e)?;
    c.set_read_timeout(Some(Duration::from_millis(300))).map_err(e)?;
    if c.read_timeout().map_err(e)? != Some(Duration::from_millis(300)) {
        return Err("read_timeout no devuelve lo fijado".into());
    }
    let t = Instant::now();
    let r = c.read(&mut [0u8; 8]);
    let dur = t.elapsed();
    match r {
        Err(x) if matches!(x.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
        otro => return Err(format!("read sin datos dio {otro:?}")),
    }
    if dur < Duration::from_millis(250) || dur > Duration::from_secs(5) {
        return Err(format!("el plazo de 300 ms tardó {dur:?}"));
    }
    if c.set_read_timeout(Some(Duration::ZERO)).is_ok() {
        return Err("aceptó un plazo de 0".into());
    }
    Ok(())
}

/// El servidor típico: acepta en un hilo y atiende cada conexión en otro.
/// Exige que los hilos compartan la tabla de descriptores.
fn hilo_por_conexion() -> R {
    let l = TcpListener::bind("127.0.0.1:0").map_err(e)?;
    let dir = l.local_addr().map_err(e)?;
    let servidor = std::thread::spawn(move || -> R {
        for _ in 0..3 {
            let (mut s, _) = l.accept().map_err(e)?;
            std::thread::spawn(move || {
                let mut b = [0u8; 16];
                let n = s.read(&mut b).unwrap_or(0);
                let _ = s.write_all(&b[..n].to_ascii_uppercase());
            });
        }
        Ok(())
    });
    for palabra in ["uno", "dos", "tres"] {
        let mut c = TcpStream::connect(dir).map_err(e)?;
        c.set_read_timeout(Some(Duration::from_secs(10))).map_err(e)?;
        c.write_all(palabra.as_bytes()).map_err(e)?;
        let mut r = String::new();
        c.read_to_string(&mut r).map_err(e)?;
        if r != palabra.to_uppercase() {
            return Err(format!("{palabra} → {r:?}"));
        }
    }
    servidor.join().map_err(|_| "el hilo servidor hizo panic".to_string())?
}

/// Un hilo abre un fichero y otro escribe en él con el mismo descriptor.
fn fichero_entre_hilos() -> R {
    use std::fs::File;
    let ruta = std::env::temp_dir().join("std-net-hilos.txt");
    let f = File::create(&ruta).map_err(e)?;
    std::thread::spawn(move || {
        let mut f = f;
        f.write_all(b"desde otro hilo").map_err(e)
    })
    .join()
    .map_err(|_| "panic".to_string())??;
    let leido = std::fs::read_to_string(&ruta).map_err(e)?;
    let _ = std::fs::remove_file(&ruta);
    if leido != "desde otro hilo" {
        return Err(format!("leído {leido:?}"));
    }
    Ok(())
}

/// `try_clone`: cerrar la copia no corta la conexión, y lector y escritor
/// pueden ir en hilos distintos sobre el mismo socket.
fn copias() -> R {
    let l = TcpListener::bind("127.0.0.1:0").map_err(e)?;
    let c = TcpStream::connect(l.local_addr().map_err(e)?).map_err(e)?;
    let (s, _) = l.accept().map_err(e)?;
    drop(s.try_clone().map_err(e)?);
    let mut escritor = c.try_clone().map_err(e)?;
    let hilo = std::thread::spawn(move || escritor.write_all(b"por la copia").map_err(e));
    let mut s = s;
    let mut b = [0u8; 12];
    s.read_exact(&mut b).map_err(e)?;
    hilo.join().map_err(|_| "panic".to_string())??;
    if &b != b"por la copia" {
        return Err(format!("leído {:?}", String::from_utf8_lossy(&b)));
    }
    // Cerrar el original deja viva la copia del fichero también.
    let ruta = std::env::temp_dir().join("std-net-copia.txt");
    let f = std::fs::File::create(&ruta).map_err(e)?;
    let mut g = f.try_clone().map_err(e)?;
    drop(f);
    g.write_all(b"copia").map_err(e)?;
    drop(g);
    let leido = std::fs::read_to_string(&ruta).map_err(e)?;
    let _ = std::fs::remove_file(&ruta);
    if leido != "copia" {
        return Err(format!("fichero por la copia: {leido:?}"));
    }
    Ok(())
}

/// Muchas conexiones a la vez: cada loopback ocupa dos entradas del kernel.
fn muchas_conexiones() -> R {
    let l = TcpListener::bind("127.0.0.1:0").map_err(e)?;
    let dir = l.local_addr().map_err(e)?;
    let mut pares = Vec::new();
    for i in 0..20u8 {
        let mut c = TcpStream::connect(dir).map_err(|x| format!("conexión {i}: {x:?}"))?;
        let (s, _) = l.accept().map_err(e)?;
        c.write_all(&[i]).map_err(e)?;
        pares.push((c, s));
    }
    for (i, (_, s)) in pares.iter_mut().enumerate() {
        let mut b = [0u8; 1];
        s.read_exact(&mut b).map_err(e)?;
        if b[0] as usize != i {
            return Err(format!("la conexión {i} trajo {}", b[0]));
        }
    }
    Ok(())
}

fn no_bloqueante() -> R {
    let l = TcpListener::bind("127.0.0.1:0").map_err(e)?;
    l.set_nonblocking(true).map_err(e)?;
    match l.accept() {
        Err(x) if x.kind() == ErrorKind::WouldBlock => {}
        otro => return Err(format!("accept sin nadie: {otro:?}")),
    }
    let mut c = TcpStream::connect(l.local_addr().map_err(e)?).map_err(e)?;
    let (mut s, _) = {
        let t = Instant::now();
        loop {
            match l.accept() {
                Ok(x) => break x,
                Err(x) if x.kind() == ErrorKind::WouldBlock && t.elapsed() < Duration::from_secs(5) => {
                    std::thread::sleep(Duration::from_millis(10))
                }
                Err(x) => return Err(format!("accept con conexión pendiente: {x:?}")),
            }
        }
    };
    s.set_nonblocking(true).map_err(e)?;
    let mut b = [0u8; 4];
    match s.read(&mut b) {
        Err(x) if x.kind() == ErrorKind::WouldBlock => {}
        otro => return Err(format!("read sin datos: {otro:?}")),
    }
    c.write_all(b"ping").map_err(e)?;
    let t = Instant::now();
    let n = loop {
        match s.read(&mut b) {
            Ok(n) => break n,
            Err(x) if x.kind() == ErrorKind::WouldBlock && t.elapsed() < Duration::from_secs(5) => {
                std::thread::sleep(Duration::from_millis(10))
            }
            Err(x) => return Err(format!("read con datos: {x:?}")),
        }
    };
    if &b[..n] != b"ping" {
        return Err(format!("leído {:?}", &b[..n]));
    }
    // Escribir sin que nadie lea: tarde o temprano WouldBlock, nunca colgarse.
    let trozo = [7u8; 4096];
    let mut total = 0usize;
    loop {
        match s.write(&trozo) {
            Ok(n) => total += n,
            Err(x) if x.kind() == ErrorKind::WouldBlock => break,
            Err(x) => return Err(format!("write tras {total} bytes: {x:?}")),
        }
        if total > 64 << 20 {
            return Err("64 MiB sin WouldBlock".into());
        }
    }
    if total == 0 {
        return Err("WouldBlock sin haber escrito nada".into());
    }
    Ok(())
}

fn rechazada() -> R {
    // Un puerto sin listener: el loopback de soso contesta ECONNREFUSED.
    match TcpStream::connect("127.0.0.1:9") {
        Err(x) if x.kind() == ErrorKind::ConnectionRefused => Ok(()),
        otro => Err(format!("{otro:?}")),
    }
}

fn puerto_ocupado() -> R {
    let a = TcpListener::bind("0.0.0.0:0").map_err(e)?;
    let dir = a.local_addr().map_err(e)?;
    if !dir.ip().is_unspecified() {
        return Err(format!("bind 0.0.0.0 informa {dir}"));
    }
    match TcpListener::bind(("0.0.0.0", dir.port())) {
        Err(x) if x.kind() == ErrorKind::AddrInUse => Ok(()),
        otro => Err(format!("segundo bind al mismo puerto: {otro:?}")),
    }
}

fn nombres() -> R {
    let v: Vec<SocketAddr> = ("localhost", 80).to_socket_addrs().map_err(e)?.collect();
    if v != [SocketAddr::from(([127, 0, 0, 1], 80))] {
        return Err(format!("localhost → {v:?}"));
    }
    let v: Vec<SocketAddr> = "10.0.2.2:8080".to_socket_addrs().map_err(e)?.collect();
    if v.len() != 1 {
        return Err(format!("IP literal → {v:?}"));
    }
    Ok(())
}

fn dns() -> R {
    let v: Vec<SocketAddr> = ("github.com", 443).to_socket_addrs().map_err(e)?.collect();
    match v.as_slice() {
        [a] if a.port() == 443 && !a.ip().is_unspecified() => Ok(()),
        otro => Err(format!("github.com → {otro:?}")),
    }
}

fn no_soportado() -> R {
    let l = TcpListener::bind("127.0.0.1:0").map_err(e)?;
    let c = TcpStream::connect(l.local_addr().map_err(e)?).map_err(e)?;
    for (que, r) in [
        ("udp", std::net::UdpSocket::bind("127.0.0.1:0").map(|_| ())),
    ] {
        match r {
            Err(x) if x.kind() == ErrorKind::Unsupported => {}
            otro => return Err(format!("{que}: {otro:?}")),
        }
    }
    Ok(())
}

fn http(destino: &str) -> R {
    let mut s = TcpStream::connect(destino).map_err(e)?;
    s.set_read_timeout(Some(Duration::from_secs(10))).map_err(e)?;
    write!(s, "GET /hola.txt HTTP/1.0\r\nHost: {destino}\r\n\r\n").map_err(e)?;
    let mut r = String::new();
    s.read_to_string(&mut r).map_err(e)?;
    if !r.starts_with("HTTP/1.") || !r.contains("hola desde el host") {
        return Err(format!("respuesta: {:?}", r.chars().take(200).collect::<String>()));
    }
    Ok(())
}

fn main() {
    let mut casos: Vec<(&str, Box<dyn Fn() -> R>)> = vec![
        ("loopback", Box::new(loopback)),
        ("plazo-lectura", Box::new(plazo_lectura)),
        ("hilo-por-conexion", Box::new(hilo_por_conexion)),
        ("fichero-entre-hilos", Box::new(fichero_entre_hilos)),
        ("copias", Box::new(copias)),
        ("muchas-conexiones", Box::new(muchas_conexiones)),
        ("no-bloqueante", Box::new(no_bloqueante)),
        ("rechazada", Box::new(rechazada)),
        ("puerto-ocupado", Box::new(puerto_ocupado)),
        ("nombres", Box::new(nombres)),
        ("dns", Box::new(dns)),
    ];
    // Lo que soso aún no tiene debe decir `Unsupported`, no fingir.
    if cfg!(target_os = "soso") {
        casos.push(("no-soportado", Box::new(no_soportado)));
    }
    if let Some(d) = std::env::args().nth(1) {
        casos.push(("http", Box::new(move || http(&d))));
    }
    let mut malos = 0;
    for (nombre, f) in &casos {
        match f() {
            Ok(()) => println!("ok {nombre}"),
            Err(m) => {
                malos += 1;
                println!("FALLO {nombre}: {m}");
            }
        }
    }
    println!("std-net: {} de {} bien", casos.len() - malos, casos.len());
    std::process::exit(if malos == 0 { 0 } else { 1 });
}
