//! `/bin/init` de la prueba `cargo xtask test-v12-encrypted-root`: comprueba
//! desde ring 3 que la raíz cifrada se lee, respeta los permisos y no se deja
//! escribir. No va en el rootfs; el código de salida es la línea que falló.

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

    // Nada se escribe, ni con un nombre nuevo.
    exige!(7, sys::open("/second", abi::O_RDWR) == -abi::EROFS);
    exige!(8, sys::open("/nuevo", abi::O_WRONLY | abi::O_CREAT) == -abi::EROFS);
    let una = |nr, p: &str| sys::raw4(nr, p.as_ptr() as u64, p.len() as u64, 0, 0);
    exige!(9, una(abi::SYS_MKDIR, "/dir") == -abi::EROFS);
    exige!(10, una(abi::SYS_UNLINK, "/second") == -abi::EROFS);
    exige!(11, sys::raw4(abi::SYS_DISK_WRITE, 0, 0, 0, 0) == -abi::EPERM);

    let dir = sys::open("/", abi::O_RDONLY);
    exige!(12, dir >= 0);
    let mut vistos = 0;
    loop {
        let mut entrada = [abi::Dirent::default()];
        let n = sys::getdents(dir as u64, &mut entrada);
        if n == 0 { break; }
        exige!(13, n > 0 && vistos < 4);
        exige!(14, entrada[0].name_bytes()
            == [&b"bin"[..], b"persistent", b"private", b"second"][vistos]);
        vistos += 1;
    }
    exige!(15, vistos == 4 && sys::close(dir as u64) == 0);

    exige!(16, sys::chdir("/bin") == 0);
    let mut cwd = [0u8; 16];
    exige!(17, sys::getcwd(&mut cwd) > 0 && &cwd[..5] == b"/bin\0");
    exige!(18, lee("../second", b"durable COW") && sys::chdir("init") == -abi::ENOTDIR);

    // Un programa entero leído de la raíz cifrada, por ruta y por PATH.
    exige!(19, espera_hijo(sys::spawn("/bin/init", "hijo"), 42));
    exige!(20, espera_hijo(sys::spawn("init", "hijo"), 42));
    exige!(21, sys::spawn("/persistent", "") == -abi::EACCES);
    println!("V12_ENCRYPTED_RING3_MS {}", sys::uptime_ms() - inicio);

    // Pasado el plazo, el kernel vuelve a preguntar al TPM y sigue sirviendo.
    sys::sleep_ms(10_500);
    exige!(22, lee("/second", b"durable COW"));
    println!("V12_ENCRYPTED_RING3_OK");
    0
}
