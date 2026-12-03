//! Prueba de tokio (sobre el mio de soso). Uso: `tokio-net [HOST:PUERTO_HTTP]`.
//! Cada caso imprime `ok <caso>` o `FALLO <caso>: <motivo>`; sale con 1 si
//! alguno falla. Corre en el runtime multihilo.

use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};

type R = Result<(), String>;

fn e<T: std::fmt::Debug>(x: T) -> String {
    format!("{x:?}")
}

/// Varios clientes a la vez, cada uno con 200 KB de ida y vuelta: más que el
/// búfer del kernel, así que hace falta esperar a poder escribir.
async fn eco_concurrente() -> R {
    const CLIENTES: usize = 6;
    const TAM: usize = 200 * 1024;
    let l = TcpListener::bind("127.0.0.1:0").await.map_err(e)?;
    let dir = l.local_addr().map_err(e)?;
    let servidor = tokio::spawn(async move {
        for _ in 0..CLIENTES {
            let (s, _) = l.accept().await?;
            tokio::spawn(async move {
                let (mut r, mut w) = s.into_split();
                tokio::io::copy(&mut r, &mut w).await
            });
        }
        Ok::<_, std::io::Error>(())
    });
    let mut tareas = Vec::new();
    for i in 0..CLIENTES {
        tareas.push(tokio::spawn(async move {
            let s = TcpStream::connect(dir).await.map_err(e)?;
            let (mut r, mut w) = s.into_split();
            let datos: Vec<u8> = (0..TAM).map(|k| (k * 7 + i) as u8).collect();
            let esperado = datos.clone();
            let escritor = tokio::spawn(async move {
                w.write_all(&datos).await?;
                w.shutdown().await
            });
            let mut vuelta = vec![0u8; TAM];
            r.read_exact(&mut vuelta).await.map_err(e)?;
            escritor.await.map_err(e)?.map_err(e)?;
            if vuelta != esperado {
                return Err(format!("cliente {i}: datos distintos"));
            }
            Ok::<_, String>(())
        }));
    }
    for t in tareas {
        t.await.map_err(e)??;
    }
    servidor.await.map_err(e)?.map_err(e)?;
    Ok(())
}

async fn temporizadores() -> R {
    let t = Instant::now();
    tokio::time::sleep(Duration::from_millis(120)).await;
    let d = t.elapsed();
    if d < Duration::from_millis(120) || d > Duration::from_secs(3) {
        return Err(format!("sleep de 120 ms duró {d:?}"));
    }
    // Un timeout sobre una lectura que nunca llega.
    let l = TcpListener::bind("127.0.0.1:0").await.map_err(e)?;
    let mut c = TcpStream::connect(l.local_addr().map_err(e)?).await.map_err(e)?;
    let _s = l.accept().await.map_err(e)?;
    let mut b = [0u8; 1];
    match tokio::time::timeout(Duration::from_millis(150), c.read(&mut b)).await {
        Err(_) => Ok(()),
        Ok(r) => Err(format!("la lectura volvió: {r:?}")),
    }
}

async fn udp() -> R {
    let a = UdpSocket::bind("127.0.0.1:0").await.map_err(e)?;
    let b = UdpSocket::bind("127.0.0.1:0").await.map_err(e)?;
    let db = b.local_addr().map_err(e)?;
    let receptor = tokio::spawn(async move {
        let mut buf = [0u8; 64];
        let mut vistos = Vec::new();
        for _ in 0..3 {
            let (n, de) = b.recv_from(&mut buf).await?;
            vistos.push((buf[..n].to_vec(), de));
        }
        Ok::<_, std::io::Error>(vistos)
    });
    tokio::time::sleep(Duration::from_millis(30)).await;
    for m in [&b"uno"[..], b"dos", b"tres"] {
        a.send_to(m, db).await.map_err(e)?;
    }
    let vistos = receptor.await.map_err(e)?.map_err(e)?;
    let da = a.local_addr().map_err(e)?;
    let textos: Vec<&[u8]> = vistos.iter().map(|(v, _)| v.as_slice()).collect();
    if textos != [&b"uno"[..], b"dos", b"tres"] || vistos.iter().any(|(_, de)| *de != da) {
        return Err(format!("recibido {vistos:?}"));
    }
    Ok(())
}

async fn canales_y_bloqueantes() -> R {
    let (tx, mut rx) = tokio::sync::mpsc::channel(4);
    for i in 0..20u32 {
        let tx = tx.clone();
        tokio::spawn(async move {
            let doble = tokio::task::spawn_blocking(move || {
                std::thread::sleep(Duration::from_millis(5));
                i * 2
            })
            .await
            .unwrap();
            tx.send(doble).await.unwrap();
        });
    }
    drop(tx);
    let mut suma = 0;
    while let Some(v) = rx.recv().await {
        suma += v;
    }
    if suma != (0..20u32).map(|i| i * 2).sum::<u32>() {
        return Err(format!("suma {suma}"));
    }
    Ok(())
}

async fn http(destino: String) -> R {
    let mut s = TcpStream::connect(&destino).await.map_err(e)?;
    s.write_all(format!("GET /hola.txt HTTP/1.0\r\nHost: {destino}\r\n\r\n").as_bytes())
        .await
        .map_err(e)?;
    let mut r = String::new();
    tokio::time::timeout(Duration::from_secs(10), s.read_to_string(&mut r))
        .await
        .map_err(|_| "sin respuesta en 10 s".to_string())?
        .map_err(e)?;
    if !r.starts_with("HTTP/1.") || !r.contains("hola desde el host") {
        return Err(format!("respuesta: {:?}", r.chars().take(200).collect::<String>()));
    }
    Ok(())
}

/// `--reposo`: sockets registrados (listener, conexión, UDP) y nada que
/// hacer durante 20 s. Sirve para mirar con `ps` desde otra sesión que el
/// reactor duerme en vez de girar.
async fn reposo() {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut c = TcpStream::connect(l.local_addr().unwrap()).await.unwrap();
    let (mut s, _) = l.accept().await.unwrap();
    let u = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let t = Instant::now();
    let (mut b, mut b2, mut b3) = ([0u8; 1], [0u8; 1], [0u8; 1]);
    // Lecturas de verdad: `readable()` puede volver sin nada (también en Linux).
    let rama = tokio::select! {
        r = c.read(&mut b) => format!("cliente leyó: {r:?}"),
        r = s.read(&mut b2) => format!("servidor leyó: {r:?}"),
        r = u.recv(&mut b3) => format!("udp: {r:?}"),
        r = l.accept() => format!("accept: {:?}", r.map(|x| x.1)),
        _ = tokio::time::sleep(Duration::from_secs(20)) => "plazo".to_string(),
    };
    println!("reposo: {rama} tras {:?}", t.elapsed());
    println!("reposo: fin");
}

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) == Some("--descarga") {
        let (destino, ruta) = (&args[2], &args[3]);
        let t = Instant::now();
        let mut s = TcpStream::connect(destino.as_str()).await.unwrap();
        s.write_all(format!("GET {ruta} HTTP/1.0\r\nHost: {destino}\r\n\r\n").as_bytes())
            .await
            .unwrap();
        let mut b = vec![0u8; 64 * 1024];
        let mut total = 0usize;
        loop {
            let n = s.read(&mut b).await.unwrap();
            if n == 0 {
                break;
            }
            total += n;
        }
        let d = t.elapsed();
        println!("descarga: {total} bytes en {d:?} ({:.0} KB/s)", total as f64 / 1024.0 / d.as_secs_f64());
        return;
    }
    if std::env::args().nth(1).as_deref() == Some("--reposo") {
        reposo().await;
        return;
    }
    let mut malos = 0;
    let mut total = 0;
    macro_rules! caso {
        ($nombre:expr, $f:expr) => {{
            total += 1;
            let r = tokio::time::timeout(Duration::from_secs(60), $f).await;
            match r {
                Ok(Ok(())) => println!("ok {}", $nombre),
                Ok(Err(m)) => {
                    malos += 1;
                    println!("FALLO {}: {m}", $nombre);
                }
                Err(_) => {
                    malos += 1;
                    println!("FALLO {}: colgado más de 60 s", $nombre);
                }
            }
        }};
    }
    caso!("eco-concurrente", eco_concurrente());
    caso!("temporizadores", temporizadores());
    caso!("udp", udp());
    caso!("canales-y-bloqueantes", canales_y_bloqueantes());
    if let Some(d) = std::env::args().nth(1) {
        caso!("http", http(d));
    }
    println!("tokio-net: {} de {} bien", total - malos, total);
    std::process::exit(if malos == 0 { 0 } else { 1 });
}
