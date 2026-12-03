//! Prueba de `File::lock` y compañía (`SYS_FLOCK`) en soso. Uso: `std-flock`.
//!
//! Lanza copias de sí mismo (`std-flock hijo …`) para tener otro proceso.
//! Cada caso imprime `ok <caso>` o `FALLO <caso>: <motivo>`; sale con 1 si
//! alguno falla. También corre en Linux, que es la referencia.

use std::fs::{File, OpenOptions, TryLockError};
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

type R = Result<(), String>;

static SIN_CERROJO: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn e<T: std::fmt::Debug>(x: T) -> String {
    format!("{x:?}")
}

fn abrir(ruta: &Path) -> std::io::Result<File> {
    OpenOptions::new().read(true).write(true).create(true).truncate(false).open(ruta)
}

fn yo() -> PathBuf {
    // `current_exe` no existe en soso; allí el programa está en el PATH.
    std::env::current_exe().unwrap_or_else(|_| PathBuf::from("std-flock"))
}

/// Lanza `std-flock hijo <orden> <ruta> [extra]` con la salida en una tubería.
fn hijo(orden: &str, ruta: &Path, extra: &str) -> Result<Child, String> {
    let mut c = Command::new(yo());
    if SIN_CERROJO.load(std::sync::atomic::Ordering::Relaxed) {
        // soso no tiene `setenv`: la variable va sólo a los hijos.
        c.env("STD_FLOCK_SIN_CERROJO", "1");
    }
    c.args(["hijo", orden, ruta.to_str().unwrap(), extra])
        .stdout(Stdio::piped())
        .spawn()
        .map_err(e)
}

/// Lee una línea del hijo (con lo que diga).
fn linea(c: &mut Child) -> Result<String, String> {
    let mut l = String::new();
    BufReader::new(c.stdout.as_mut().unwrap()).read_line(&mut l).map_err(e)?;
    Ok(l.trim().to_string())
}

fn termina(mut c: Child) -> Result<String, String> {
    let mut resto = String::new();
    c.stdout.as_mut().unwrap().read_to_string(&mut resto).map_err(e)?;
    let st = c.wait().map_err(e)?;
    if !st.success() {
        return Err(format!("el hijo salió con {st:?}: {resto}"));
    }
    Ok(resto.trim().to_string())
}

fn intento(f: &File, exclusivo: bool) -> &'static str {
    let r = if exclusivo { f.try_lock() } else { f.try_lock_shared() };
    match r {
        Ok(()) => "tomado",
        Err(TryLockError::WouldBlock) => "ocupado",
        Err(TryLockError::Error(_)) => "error",
    }
}

/// Lado del hijo. Escribe una línea por paso para que el padre lo siga.
fn modo_hijo(orden: &str, ruta: &Path, extra: &str) {
    let f = abrir(ruta).unwrap();
    match orden {
        // Intenta los dos modos sin esperar y dice qué pasó.
        "probar" => {
            let ex = intento(&f, true);
            let _ = f.unlock();
            let sh = intento(&f, false);
            println!("ex={ex} sh={sh}");
        }
        // Espera el cerrojo y dice cuánto tardó.
        "esperar" => {
            println!("esperando");
            let t = Instant::now();
            f.lock().unwrap();
            println!("{}", t.elapsed().as_millis());
        }
        // Lo toma y sale sin soltarlo.
        "tomar-y-salir" => {
            f.lock().unwrap();
            println!("tomado");
        }
        // Lo toma, cierra el fichero y se queda vivo hasta que le cierren stdin.
        "tomar-y-cerrar" => {
            f.lock().unwrap();
            drop(f);
            println!("cerrado");
            let mut s = String::new();
            let _ = std::io::stdin().read_line(&mut s);
        }
        // `extra` vueltas de leer-sumar-escribir con el cerrojo de `ruta`.
        "sumar" => {
            let n: u32 = extra.parse().unwrap();
            let contador = ruta.with_extension("cuenta");
            let sin = std::env::var_os("STD_FLOCK_SIN_CERROJO").is_some();
            for _ in 0..n {
                if !sin {
                    f.lock().unwrap();
                }
                let mut s = String::new();
                File::open(&contador).unwrap().read_to_string(&mut s).unwrap();
                let v: u32 = s.trim().parse().unwrap();
                // Dar ocasión a otro proceso de colarse si el cerrojo no excluye.
                std::thread::yield_now();
                std::fs::write(&contador, format!("{}", v + 1)).unwrap();
                if !sin {
                    f.unlock().unwrap();
                }
            }
            println!("hecho");
        }
        // Coge el cerrojo y lo retiene `extra` segundos (para mirar con `ps`).
        "retener" => {
            f.lock().unwrap();
            std::thread::sleep(Duration::from_secs(extra.parse().unwrap()));
        }
        _ => panic!("orden desconocida {orden}"),
    }
}

fn ruta(nombre: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!("std-flock-{nombre}"));
    let _ = std::fs::remove_file(&p);
    p
}

fn excluye() -> R {
    let p = ruta("excluye");
    let f = abrir(&p).map_err(e)?;
    f.lock().map_err(e)?;
    let r = termina(hijo("probar", &p, "")?)?;
    if r != "ex=ocupado sh=ocupado" {
        return Err(format!("con exclusivo cogido, el otro proceso: {r}"));
    }
    f.unlock().map_err(e)?;
    let r = termina(hijo("probar", &p, "")?)?;
    if r != "ex=tomado sh=tomado" {
        return Err(format!("ya suelto, el otro proceso: {r}"));
    }
    Ok(())
}

fn compartido() -> R {
    let p = ruta("compartido");
    let f = abrir(&p).map_err(e)?;
    f.lock_shared().map_err(e)?;
    let r = termina(hijo("probar", &p, "")?)?;
    if r != "ex=ocupado sh=tomado" {
        return Err(format!("con compartido cogido, el otro proceso: {r}"));
    }
    Ok(())
}

fn espera() -> R {
    let p = ruta("espera");
    let f = abrir(&p).map_err(e)?;
    f.lock().map_err(e)?;
    let mut h = hijo("esperar", &p, "")?;
    if linea(&mut h)? != "esperando" {
        return Err("el hijo no arrancó".into());
    }
    std::thread::sleep(Duration::from_millis(1500));
    f.unlock().map_err(e)?;
    let ms: u64 = termina(h)?.parse().map_err(e)?;
    if !(1000..10_000).contains(&ms) {
        return Err(format!("el hijo esperó {ms} ms; se soltó a los ~1500"));
    }
    Ok(())
}

fn muerte_suelta() -> R {
    let p = ruta("muerte");
    let r = termina(hijo("tomar-y-salir", &p, "")?)?;
    if r != "tomado" {
        return Err(format!("hijo: {r}"));
    }
    let f = abrir(&p).map_err(e)?;
    match intento(&f, true) {
        "tomado" => Ok(()),
        x => Err(format!("tras morir el dueño: {x}")),
    }
}

fn cerrar_suelta() -> R {
    let p = ruta("cerrar");
    let mut h = Command::new(yo())
        .args(["hijo", "tomar-y-cerrar", p.to_str().unwrap(), ""])
        .stdout(Stdio::piped())
        .stdin(Stdio::piped())
        .spawn()
        .map_err(e)?;
    if linea(&mut h)? != "cerrado" {
        return Err("el hijo no llegó a cerrar".into());
    }
    let f = abrir(&p).map_err(e)?;
    let x = intento(&f, true);
    drop(h.stdin.take());
    termina(h)?;
    if x != "tomado" {
        return Err(format!("con el dueño vivo pero el fichero cerrado: {x}"));
    }
    Ok(())
}

/// El dueño es el proceso: lo toma un hilo y lo suelta otro.
fn hilos() -> R {
    let p = ruta("hilos");
    let f = std::sync::Arc::new(abrir(&p).map_err(e)?);
    let g = f.clone();
    std::thread::spawn(move || g.lock().unwrap()).join().map_err(e)?;
    let r = termina(hijo("probar", &p, "")?)?;
    if r != "ex=ocupado sh=ocupado" {
        return Err(format!("tomado por un hilo, el otro proceso: {r}"));
    }
    let g = f.clone();
    std::thread::spawn(move || g.unlock().unwrap()).join().map_err(e)?;
    let r = termina(hijo("probar", &p, "")?)?;
    if r != "ex=tomado sh=tomado" {
        return Err(format!("soltado por otro hilo, el otro proceso: {r}"));
    }
    Ok(())
}

/// Varios procesos suman sobre el mismo fichero con el cerrojo: no se pierde
/// ninguna suma.
fn contador() -> R {
    let p = ruta("contador");
    std::fs::write(p.with_extension("cuenta"), "0").map_err(e)?;
    let (procesos, vueltas) = (4, 40);
    let hs: Vec<Child> = (0..procesos)
        .map(|_| hijo("sumar", &p, &vueltas.to_string()))
        .collect::<Result<_, _>>()?;
    for h in hs {
        termina(h)?;
    }
    let v = std::fs::read_to_string(p.with_extension("cuenta")).map_err(e)?;
    if v.trim() != (procesos * vueltas).to_string() {
        return Err(format!("contador = {v}, esperaba {}", procesos * vueltas));
    }
    Ok(())
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) == Some("hijo") {
        modo_hijo(&args[2], Path::new(&args[3]), args.get(4).map_or("", String::as_str));
        return;
    }
    // `--sin-cerrojo`: el caso del contador sin coger el cerrojo, para ver que
    // sin él se pierden sumas (si no, el caso no demostraría nada).
    if args.get(1).map(String::as_str) == Some("--sin-cerrojo") {
        SIN_CERROJO.store(true, std::sync::atomic::Ordering::Relaxed);
        println!("sin cerrojo: {:?}", contador());
        return;
    }
    let casos: Vec<(&str, fn() -> R)> = vec![
        ("excluye", excluye),
        ("compartido", compartido),
        ("espera", espera),
        ("muerte-suelta", muerte_suelta),
        ("cerrar-suelta", cerrar_suelta),
        ("hilos", hilos),
        ("contador", contador),
    ];
    let mut bien = 0;
    for (nombre, f) in &casos {
        match f() {
            Ok(()) => {
                bien += 1;
                println!("ok {nombre}")
            }
            Err(m) => println!("FALLO {nombre}: {m}"),
        }
    }
    println!("std-flock: {bien} de {} bien", casos.len());
    if bien != casos.len() {
        std::process::exit(1);
    }
}
