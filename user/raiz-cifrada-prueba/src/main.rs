//! `/bin/init` de la prueba `cargo xtask test-v12-encrypted-root`: comprueba
//! desde ring 3 que la raíz cifrada se lee, se escribe, respeta los permisos y
//! conserva lo escrito en el arranque siguiente. No va en el rootfs; el código
//! de salida es la comprobación que falló.

#![no_std]
#![no_main]

extern crate alloc;

use alloc::string::String;
use libsoso::{abi, println, sys};

libsoso::entry!(main);

/// Cada comprobación con su número, para saber cuál falló.
macro_rules! exige {
    ($n:expr, $ok:expr) => {
        if !$ok {
            println!("V12_ENCRYPTED_RING3_FAILED {}", $n);
            return $n;
        }
    };
}

fn lee(ruta: &str, espera: &[u8]) -> bool {
    let fd = sys::open(ruta, abi::O_RDONLY);
    if fd < 0 { return false; }
    let mut datos = [0u8; 32];
    let n = sys::read(fd as u64, &mut datos);
    sys::close(fd as u64) == 0 && n == espera.len() as i64 && &datos[..espera.len()] == espera
}

fn espera_hijo(pid: i64, codigo: u8) -> bool {
    pid > 0 && sys::wait() == Ok((pid as u64, codigo))
}

/// Abre, escribe todo y cierra.
fn escribe(ruta: &str, modo: u64, datos: &[u8]) -> bool {
    let fd = sys::open(ruta, modo);
    fd >= 0 && sys::write(fd as u64, datos) == datos.len() as i64 && sys::close(fd as u64) == 0
}

fn main(args: &[String]) -> u8 {
    if args.first().is_some_and(|a| a == "hijo") {
        return if lee("/persistent", b"before restart") { 42 } else { 1 };
    }
    let inicio = sys::uptime_ms();
    exige!(1, sys::getpid() == 1);
    exige!(2, lee("/persistent", b"before restart") && lee("/second", b"durable COW"));
    let mut st = abi::Stat::default();
    exige!(3, sys::stat("/persistent", &mut st) == 0 && st.size == 14
        && st.file_type == abi::FILE_TYPE_REGULAR);

    // El UID 0 no salta los permisos de otro usuario.
    exige!(4, sys::open("/private", abi::O_RDONLY) == -abi::EACCES);
    exige!(5, sys::open("/nada", abi::O_RDONLY) == -abi::ENOENT);
    exige!(6, sys::open("/persistent/x", abi::O_RDONLY) == -abi::ENOTDIR);

    // Ni para escribir, ni hay otro camino hasta el disco.
    exige!(7, sys::open("/private", abi::O_WRONLY) == -abi::EACCES);
    exige!(8, sys::truncate("/private", 0) == -abi::EACCES);
    exige!(9, sys::open("/bin", abi::O_RDWR) == -abi::EISDIR);
    exige!(11, sys::raw4(abi::SYS_DISK_WRITE, 0, 0, 0, 0) == -abi::EPERM);

    // El segundo arranque encuentra lo que dejó el primero.
    let segundo = sys::stat("/datos", &mut st) == 0;
    exige!(10, !segundo || lee("/datos/nota", b"segunda"));
    let nombres: &[&[u8]] = if segundo { &[b"bin", b"datos", b"persistent", b"private", b"second", b"var"] }
        else { &[b"bin", b"persistent", b"private", b"second", b"var"] };

    let dir = sys::open("/", abi::O_RDONLY);
    exige!(12, dir >= 0);
    let mut vistos = 0;
    loop {
        let mut entrada = [abi::Dirent::default()];
        let n = sys::getdents(dir as u64, &mut entrada);
        if n == 0 { break; }
        exige!(13, n > 0 && vistos < nombres.len());
        exige!(14, entrada[0].name_bytes() == nombres[vistos]);
        vistos += 1;
    }
    exige!(15, vistos == nombres.len() && sys::close(dir as u64) == 0);

    exige!(16, sys::chdir("/bin") == 0);
    let mut cwd = [0u8; 16];
    exige!(17, sys::getcwd(&mut cwd) > 0 && &cwd[..5] == b"/bin\0");
    exige!(18, lee("../second", b"durable COW") && sys::chdir("init") == -abi::ENOTDIR);

    // Un programa entero leído de la raíz cifrada, por ruta y por PATH.
    exige!(19, espera_hijo(sys::spawn("/bin/init", "hijo"), 42));
    exige!(20, espera_hijo(sys::spawn("init", "hijo"), 42));
    exige!(21, sys::spawn("/persistent", "") == -abi::EACCES);
    println!("V12_ENCRYPTED_RING3_MS {}", sys::uptime_ms() - inicio);

    let inicio = sys::uptime_ms();
    if !segundo { exige!(30, sys::mkdir("/datos") == 0); }
    exige!(31, sys::mkdir("/datos") == -abi::EEXIST);
    // El nombre final se sustituye de una vez por el fichero nuevo.
    exige!(32, escribe("/datos/otra", abi::O_WRONLY | abi::O_CREAT | abi::O_EXCL, b"primera"));
    exige!(33, sys::open("/datos/otra", abi::O_WRONLY | abi::O_CREAT | abi::O_EXCL) == -abi::EEXIST);
    let fd = sys::open("/datos/otra", abi::O_RDWR);
    exige!(34, fd >= 0 && sys::pwrite(fd as u64, b"P", 0) == 1 && sys::fsync(fd as u64) == 0);
    let mut datos = [0u8; 7];
    exige!(35, sys::read(fd as u64, &mut datos) == 7 && &datos == b"Primera" && sys::close(fd as u64) == 0);
    exige!(36, escribe("/datos/otra", abi::O_WRONLY | abi::O_APPEND, b" linea"));
    exige!(37, lee("/datos/otra", b"Primera linea"));
    exige!(38, sys::truncate("/datos/otra", 7) == 0 && lee("/datos/otra", b"Primera"));
    exige!(39, sys::rename("/datos/otra", "/datos/nota") == 0 && lee("/datos/nota", b"Primera"));
    exige!(40, sys::open("/datos/otra", abi::O_RDONLY) == -abi::ENOENT);
    exige!(41, escribe("/datos/nota", abi::O_WRONLY | abi::O_TRUNC, b"segunda"));
    exige!(42, sys::unlink("/datos") == -abi::ENOTEMPTY);
    exige!(43, sys::rename("/datos", "/datos/dentro") == -abi::EINVAL);

    // Quien está dentro de un directorio sigue en él aunque cambie de nombre.
    exige!(44, sys::chdir("/datos") == 0 && sys::rename("/datos", "/movido") == 0);
    exige!(45, lee("nota", b"segunda") && sys::getcwd(&mut cwd) > 0 && &cwd[..8] == b"/movido\0");
    exige!(46, sys::rename("/movido", "/datos") == 0 && sys::chdir("/") == 0);

    // Enlaces simbólicos: se siguen, se leen y se borran sin tocar el destino.
    exige!(52, sys::symlink("nota", "/datos/enlace") == 0 && lee("/datos/enlace", b"segunda"));
    let mut destino = [0u8; 16];
    exige!(53, sys::readlink("/datos/enlace", &mut destino) == 4 && &destino[..4] == b"nota");
    exige!(54, sys::lstat("/datos/enlace", &mut st) == 0 && st.file_type == abi::FILE_TYPE_SYMLINK && st.size == 4);
    exige!(55, sys::stat("/datos/enlace", &mut st) == 0 && st.file_type == abi::FILE_TYPE_REGULAR && st.size == 7);
    exige!(56, sys::symlink("/datos", "/datos/aqui") == 0 && lee("/datos/aqui/enlace", b"segunda"));
    exige!(57, sys::chdir("/datos/aqui") == 0 && sys::getcwd(&mut cwd) > 0 && &cwd[..7] == b"/datos\0"
        && sys::chdir("/") == 0);
    exige!(58, sys::symlink("/bin/init", "/datos/programa") == 0
        && espera_hijo(sys::spawn("/datos/programa", "hijo"), 42));
    exige!(59, sys::symlink("bucle", "/datos/bucle") == 0 && sys::open("/datos/bucle", abi::O_RDONLY) == -40);
    exige!(60, sys::symlink("nota", "/datos/enlace") == -abi::EEXIST);
    for enlace in ["/datos/enlace", "/datos/aqui", "/datos/programa", "/datos/bucle"] {
        exige!(61, sys::unlink(enlace) == 0);
    }
    exige!(62, lee("/datos/nota", b"segunda") && sys::open("/datos/enlace", abi::O_RDONLY) == -abi::ENOENT);

    // El espacio libre baja al llenarlo y vuelve al borrar.
    let libre = || { let mut fs = abi::FsInfo::default(); if sys::fsinfo(&mut fs) == 0 { fs.free_blocks } else { 0 } };
    let antes = libre();
    exige!(63, antes > 0);

    // Un disco lleno es un error de quien escribe, no de la raíz.
    let fd = sys::open("/datos/lleno", abi::O_WRONLY | abi::O_CREAT);
    exige!(47, fd >= 0);
    let bloque = alloc::vec![7u8; 16 * 1024];
    let mut escritos = 0;
    let fin = loop {
        let n = sys::write(fd as u64, &bloque);
        if n != bloque.len() as i64 || escritos == 64 { break n; }
        escritos += 1;
    };
    println!("V12_ENCRYPTED_RING3_FULL {escritos} {fin}");
    exige!(48, fin == -abi::ENOSPC && escritos > 0);
    exige!(49, sys::stat("/datos/lleno", &mut st) == 0 && st.size == escritos * bloque.len() as u64);
    let lleno = libre();
    exige!(64, lleno < antes);
    exige!(50, sys::close(fd as u64) == 0 && sys::unlink("/datos/lleno") == 0);
    exige!(65, libre() > lleno);
    exige!(51, escribe("/datos/otra", abi::O_WRONLY, b"cabe") && sys::unlink("/datos/otra") == 0);
    println!("V12_ENCRYPTED_RING3_WRITE_MS {}", sys::uptime_ms() - inicio);

    // Pasado el plazo, el kernel vuelve a preguntar al TPM y sigue sirviendo.
    sys::sleep_ms(10_500);
    exige!(22, lee("/second", b"durable COW") && lee("/datos/nota", b"segunda"));
    println!("V12_ENCRYPTED_RING3_OK");
    0
}
