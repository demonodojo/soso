//! Volver a lanzar un programa con capacidades que esta sesión no tiene.
//!
//! En una raíz v12 las sesiones son uid 0 sin capacidades, y el kernel sólo las
//! concede al lanzar un programa que figure en su política. Una orden que las
//! necesita se relanza a sí misma en vez de pedir a la persona que escriba
//! `capa …` delante. En v11 ninguna syscall las exige y no se llega aquí.

use crate::{abi, sys};

/// Lanza `ruta` con `mascara`, la misma entrada y salida, y espera. Devuelve
/// su código de salida, o el errno negativo si no se pudo lanzar.
pub fn relanzar(ruta: &str, argv: &[&str], mascara: u64) -> Result<u8, i64> {
    let r = sys::cap_request(mascara);
    if r < 0 {
        return Err(r);
    }
    // Lanzar un hijo puede llevarse los descriptores: se le dan copias.
    let copias = [sys::dup(0), sys::dup(1), sys::dup(2)];
    let fd = |i: usize| if copias[i] < 0 { abi::FD_CLOSED } else { copias[i] as u64 };
    let pid = sys::spawn_io_full(ruta, argv, &[], [fd(0), fd(1), fd(2), abi::FD_KERNEL_LOG]);
    for copia in copias {
        if copia >= 0 {
            let _ = sys::close(copia as u64);
        }
    }
    if pid < 0 {
        return Err(pid);
    }
    loop {
        match sys::waitpid(pid, 0) {
            Ok(Some((_, tipo, codigo))) if tipo == abi::WAIT_EXIT => return Ok(codigo),
            Ok(_) => continue,
            Err(e) => return Err(e),
        }
    }
}
