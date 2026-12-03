//! Prueba de `std::net` en soso. Uso: `std-net [HOST:PUERTO_HTTP [HOST:PUERTO_ECO_UDP]]`.
//! Cada caso imprime `ok <caso>` o `FALLO <caso>: <motivo>`; sale con 1 si
//! alguno falla.

use std::io::{ErrorKind, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream, ToSocketAddrs, UdpSocket};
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

/// `shutdown(Write)`: el servidor lee hasta el fin de flujo y aún puede
/// contestar; el cliente sigue leyendo.
fn medio_cierre() -> R {
    let l = TcpListener::bind("127.0.0.1:0").map_err(e)?;
    let mut c = TcpStream::connect(l.local_addr().map_err(e)?).map_err(e)?;
    let (mut s, _) = l.accept().map_err(e)?;
    c.write_all(b"pregunta").map_err(e)?;
    c.shutdown(std::net::Shutdown::Write).map_err(e)?;
    if c.write(b"x").is_ok() {
        return Err("escribir tras shutdown(Write) no falló".into());
    }
    let mut todo = Vec::new();
    s.read_to_end(&mut todo).map_err(e)?;
    if todo != b"pregunta" {
        return Err(format!("el servidor leyó {todo:?}"));
    }
    s.write_all(b"respuesta").map_err(e)?;
    drop(s);
    let mut r = Vec::new();
    c.read_to_end(&mut r).map_err(e)?;
    if r != b"respuesta" {
        return Err(format!("el cliente leyó {r:?}"));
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
        ("peek", c.peek(&mut [0u8; 1]).map(|_| ())),
    ] {
        match r {
            Err(x) if x.kind() == ErrorKind::Unsupported => {}
            otro => return Err(format!("{que}: {otro:?}")),
        }
    }
    Ok(())
}

/// UDP local: ida y vuelta, remitente, truncado, plazos, `connect` con su
/// filtro, copias entre hilos y `0.0.0.0` recibiendo de 127.0.0.1.
fn udp_local() -> R {
    let a = UdpSocket::bind("127.0.0.1:0").map_err(e)?;
    let b = UdpSocket::bind("127.0.0.1:0").map_err(e)?;
    let (da, db) = (a.local_addr().map_err(e)?, b.local_addr().map_err(e)?);
    if da.port() == 0 || da.port() == db.port() || da.ip() != Ipv4Addr::LOCALHOST {
        return Err(format!("direcciones {da} {db}"));
    }
    if UdpSocket::bind(da).map_err(|x| x.kind()).err() != Some(ErrorKind::AddrInUse) {
        return Err("el mismo puerto dos veces".into());
    }
    a.send_to(b"uno", db).map_err(e)?;
    let mut buf = [0u8; 64];
    let (n, de) = b.recv_from(&mut buf).map_err(e)?;
    if &buf[..n] != b"uno" || de != da {
        return Err(format!("recibido {:?} de {de}", &buf[..n]));
    }
    // Un datagrama de 10 en un búfer de 4: llegan 4 y el resto se pierde.
    a.send_to(b"0123456789", db).map_err(e)?;
    a.send_to(b"siguiente", db).map_err(e)?;
    let mut corto = [0u8; 4];
    let (n, _) = b.recv_from(&mut corto).map_err(e)?;
    let (m, _) = b.recv_from(&mut buf).map_err(e)?;
    if &corto[..n] != b"0123" || &buf[..m] != b"siguiente" {
        return Err(format!("truncado: {:?} / {:?}", &corto[..n], &buf[..m]));
    }
    // Plazo de lectura y no bloqueante, sin nada pendiente.
    b.set_read_timeout(Some(Duration::from_millis(150))).map_err(e)?;
    let t = Instant::now();
    match b.recv_from(&mut buf) {
        Err(x) if matches!(x.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
        otro => return Err(format!("recv con plazo: {otro:?}")),
    }
    if t.elapsed() < Duration::from_millis(100) || t.elapsed() > Duration::from_secs(3) {
        return Err(format!("el plazo de 150 ms duró {:?}", t.elapsed()));
    }
    b.set_read_timeout(None).map_err(e)?;
    b.set_nonblocking(true).map_err(e)?;
    match b.recv_from(&mut buf) {
        Err(x) if x.kind() == ErrorKind::WouldBlock => {}
        otro => return Err(format!("recv no bloqueante: {otro:?}")),
    }
    b.set_nonblocking(false).map_err(e)?;
    // connect: send/recv con el par, y lo de otros se descarta.
    let otro = UdpSocket::bind("127.0.0.1:0").map_err(e)?;
    b.connect(da).map_err(e)?;
    if b.peer_addr().map_err(e)? != da {
        return Err("peer_addr tras connect".into());
    }
    otro.send_to(b"intruso", db).map_err(e)?;
    a.send_to(b"del par", db).map_err(e)?;
    let n = b.recv(&mut buf).map_err(e)?;
    if &buf[..n] != b"del par" {
        return Err(format!("connect no filtró: {:?}", String::from_utf8_lossy(&buf[..n])));
    }
    b.send(b"respuesta").map_err(e)?;
    let (n, de) = a.recv_from(&mut buf).map_err(e)?;
    if &buf[..n] != b"respuesta" || de != db {
        return Err(format!("send conectado: {:?} de {de}", &buf[..n]));
    }
    // Copia en otro hilo que espera sin plazo mientras este envía.
    let copia = a.try_clone().map_err(e)?;
    let hilo = std::thread::spawn(move || {
        let mut b = [0u8; 16];
        copia.recv_from(&mut b).map(|(n, _)| b[..n].to_vec())
    });
    std::thread::sleep(Duration::from_millis(50));
    b.send(b"al hilo").map_err(e)?;
    let v = hilo.join().map_err(|_| "panic".to_string())?.map_err(e)?;
    if v != b"al hilo" {
        return Err(format!("hilo recibió {v:?}"));
    }
    // 0.0.0.0 también recibe lo local.
    let todas = UdpSocket::bind("0.0.0.0:0").map_err(e)?;
    let puerto = todas.local_addr().map_err(e)?.port();
    a.send_to(&[7u8; 9000], ("127.0.0.1", puerto)).map_err(e)?;
    let mut grande = [0u8; 9000];
    let (n, _) = todas.recv_from(&mut grande).map_err(e)?;
    if n != 9000 || grande.iter().any(|&x| x != 7) {
        return Err(format!("datagrama local de 9000: {n}"));
    }
    Ok(())
}

/// Eco UDP del host: ida y vuelta por la red de verdad.
fn udp_eco(destino: &str) -> R {
    let s = UdpSocket::bind("0.0.0.0:0").map_err(e)?;
    s.set_read_timeout(Some(Duration::from_secs(3))).map_err(e)?;
    s.connect(destino).map_err(e)?;
    for i in 0..5u8 {
        let msg = [b'e', b'c', b'o', b'0' + i];
        s.send(&msg).map_err(e)?;
        let mut b = [0u8; 64];
        let n = s.recv(&mut b).map_err(|x| format!("eco {i}: {x:?}"))?;
        if b[..n] != msg {
            return Err(format!("eco {i}: {:?}", &b[..n]));
        }
    }
    Ok(())
}

/// Topes propios de soso: hacia la red no se fragmenta.
fn udp_limites() -> R {
    let s = UdpSocket::bind("0.0.0.0:0").map_err(e)?;
    match s.send_to(&[0u8; 2000], "10.0.2.2:9") {
        Err(x) if x.kind() == ErrorKind::InvalidInput => {}
        otro => return Err(format!("2000 bytes a la red: {otro:?}")),
    }
    s.send_to(&[0u8; 1472], "10.0.2.2:9").map_err(e)?;
    let local = UdpSocket::bind("127.0.0.1:0").map_err(e)?;
    match local.send_to(b"x", "10.0.2.2:9") {
        Err(x) if x.kind() == ErrorKind::NetworkUnreachable => {}
        otro => return Err(format!("ligado a 127.0.0.1 hacia la red: {otro:?}")),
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

/// `--descarga HOST:PUERTO RUTA`: GET y velocidad (para comparar con tokio).
fn descarga(destino: &str, ruta: &str) {
    let t = Instant::now();
    let mut s = TcpStream::connect(destino).unwrap();
    write!(s, "GET {ruta} HTTP/1.0\r\nHost: {destino}\r\n\r\n").unwrap();
    let mut b = vec![0u8; 64 * 1024];
    let mut total = 0usize;
    loop {
        let n = s.read(&mut b).unwrap();
        if n == 0 {
            break;
        }
        total += n;
    }
    let d = t.elapsed();
    println!("descarga: {total} bytes en {d:?} ({:.0} KB/s)", total as f64 / 1024.0 / d.as_secs_f64());
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) == Some("--descarga") {
        descarga(&args[2], &args[3]);
        return;
    }
    let mut casos: Vec<(&str, Box<dyn Fn() -> R>)> = vec![
        ("loopback", Box::new(loopback)),
        ("plazo-lectura", Box::new(plazo_lectura)),
        ("hilo-por-conexion", Box::new(hilo_por_conexion)),
        ("fichero-entre-hilos", Box::new(fichero_entre_hilos)),
        ("copias", Box::new(copias)),
        ("muchas-conexiones", Box::new(muchas_conexiones)),
        ("no-bloqueante", Box::new(no_bloqueante)),
        ("medio-cierre", Box::new(medio_cierre)),
        ("rechazada", Box::new(rechazada)),
        ("puerto-ocupado", Box::new(puerto_ocupado)),
        ("nombres", Box::new(nombres)),
        ("dns", Box::new(dns)),
        ("udp-local", Box::new(udp_local)),
    ];
    // Lo que soso aún no tiene debe decir `Unsupported`, no fingir.
    if cfg!(target_os = "soso") {
        casos.push(("no-soportado", Box::new(no_soportado)));
        casos.push(("udp-limites", Box::new(udp_limites)));
    }
    if let Some(d) = std::env::args().nth(1) {
        casos.push(("http", Box::new(move || http(&d))));
    }
    if let Some(d) = std::env::args().nth(2) {
        casos.push(("udp-eco", Box::new(move || udp_eco(&d))));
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
