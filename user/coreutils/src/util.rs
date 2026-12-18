//! Utilidades compartidas entre los coreutils de soso.

extern crate alloc;

use core::result::Result;
use libsoso::{abi, errno_str, sys};

/// Lee un fichero entero a memoria.
pub fn leer_fichero(path: &str) -> Result<alloc::vec::Vec<u8>, i64> {
    let fd = sys::open(path, abi::O_RDONLY);
    if fd < 0 {
        return Err(fd);
    }
    let mut out = alloc::vec::Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        let n = sys::read(fd as u64, &mut buf);
        if n < 0 {
            sys::close(fd as u64);
            return Err(n);
        }
        if n == 0 {
            break;
        }
        if n as usize > buf.len() || out.try_reserve(n as usize).is_err() {
            let _ = sys::close(fd as u64);
            return Err(-abi::ENOMEM);
        }
        out.extend_from_slice(&buf[..n as usize]);
    }
    let rc = sys::close(fd as u64);
    if rc < 0 { return Err(rc); }
    Ok(out)
}

/// Escribe un búfer creando o truncando el destino.
pub fn escribir_fichero(path: &str, data: &[u8]) -> Result<(), i64> {
    let fd = sys::open(path, abi::O_WRONLY | abi::O_CREAT | abi::O_TRUNC);
    if fd < 0 {
        return Err(fd);
    }
    // v12 transactions deliberately admit bounded writes. write_all
    // handles short writes; preserve the real errno (ENOSPC, EROFS, etc.).
    let written = sys::write_all(fd as u64, data);
    let closed = sys::close(fd as u64);
    written?;
    if closed < 0 { return Err(closed); }
    Ok(())
}

pub fn err_path(path: &str, rc: i64) {
    libsoso::println!("{path}: {}", errno_str(rc));
}
