//! Servidores conocidos: `[maquina]:puerto tipo base64`, una línea por clave,
//! como el `known_hosts` de OpenSSH.

use alloc::format;
use alloc::string::String;

#[derive(Debug, PartialEq, Eq)]
pub enum Veredicto {
    Conocida,
    /// De este servidor no se sabe nada.
    Nueva,
    /// Se conocía otra: o cambió, o alguien se hace pasar por él.
    Distinta,
}

fn nombre(maquina: &str, puerto: u16) -> String {
    format!("[{}]:{puerto}", maquina.to_ascii_lowercase())
}

pub fn mirar(fichero: &str, maquina: &str, puerto: u16, tipo: &str, cable: &[u8]) -> Veredicto {
    let (quien, clave) = (nombre(maquina, puerto), crate::base64::codificar(cable, true));
    let mut visto = false;
    for l in fichero.lines() {
        let mut p = l.split_ascii_whitespace();
        if p.next() != Some(&quien) { continue; }
        visto = true;
        if p.next() == Some(tipo) && p.next() == Some(&clave) { return Veredicto::Conocida; }
    }
    if visto { Veredicto::Distinta } else { Veredicto::Nueva }
}

pub fn linea(maquina: &str, puerto: u16, tipo: &str, cable: &[u8]) -> String {
    format!("{} {tipo} {}\n", nombre(maquina, puerto), crate::base64::codificar(cable, true))
}

/// El fichero sin ese servidor, o `None` si no estaba.
pub fn olvidar(fichero: &str, maquina: &str, puerto: u16) -> Option<String> {
    let quien = nombre(maquina, puerto);
    let suya = |l: &&str| l.split_ascii_whitespace().next() == Some(&quien);
    fichero.lines().any(|l| suya(&l)).then(||
        fichero.lines().filter(|l| !suya(l)).map(|l| format!("{l}\n")).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn una_clave_distinta_nunca_pasa_por_nueva() {
        let f = linea("Casa", 22, "a", b"1") + &linea("casa", 2222, "a", b"2");
        assert_eq!(mirar(&f, "casa", 22, "a", b"1"), Veredicto::Conocida);
        assert_eq!(mirar(&f, "casa", 22, "a", b"2"), Veredicto::Distinta);
        // Otro tipo de clave tampoco es «nueva»: sería la forma de colarse.
        assert_eq!(mirar(&f, "casa", 22, "b", b"1"), Veredicto::Distinta);
        assert_eq!(mirar(&f, "otra", 22, "a", b"1"), Veredicto::Nueva);
        let sin = olvidar(&f, "CASA", 22).unwrap();
        assert_eq!(mirar(&sin, "casa", 22, "a", b"1"), Veredicto::Nueva);
        assert_eq!(mirar(&sin, "casa", 2222, "a", b"2"), Veredicto::Conocida);
        assert_eq!(olvidar(&sin, "casa", 22), None);
    }
}
