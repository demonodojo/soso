//! Lo que comparten el servicio `soso-tls` y su cliente `tls`.
//!
//! ## Protocolo
//!
//! Un programa se conecta por TCP a `127.0.0.1:7443` ([`PUERTO`]) y manda una
//! línea:
//!
//! ```text
//! HOST[:PUERTO][ pq]\n
//! ```
//!
//! `PUERTO` es 443 si falta. Con ` pq` sólo se acepta el intercambio de claves
//! post-cuántico (`X25519MLKEM768`): si el servidor no lo habla, la conexión
//! falla en vez de caer a uno clásico. Sin él, `X25519MLKEM768` va el primero
//! y el servidor elige.
//!
//! El servicio contesta con una línea:
//!
//! ```text
//! OK VERSIÓN GRUPO SUITE\n      p. ej. OK TLSv1_3 X25519MLKEM768 TLS13_AES_256_GCM_SHA384
//! ERR MOTIVO\n
//! ```
//!
//! Tras el `OK`, lo que el programa escriba sale cifrado hacia `HOST` y lo que
//! `HOST` mande llega en claro. Cerrar la escritura (shutdown) no corta la
//! respuesta; la conexión acaba cuando el servidor cierra.

#![no_std]

extern crate alloc;

use alloc::string::String;
use alloc::vec::Vec;

/// Puerto del servicio en loopback.
pub const PUERTO: u16 = 7443;
/// Raíces de confianza añadidas a las de webpki (PEM, varias seguidas).
pub const RAICES: &str = "/etc/tls/raices.pem";

/// Petición ya leída de la primera línea.
#[derive(Debug, PartialEq, Eq)]
pub struct Peticion {
    pub host: String,
    pub puerto: u16,
    pub solo_pq: bool,
}

/// Interpreta `HOST[:PUERTO][ pq]`.
pub fn leer_peticion(linea: &str) -> Result<Peticion, &'static str> {
    let mut partes = linea.split_ascii_whitespace();
    let destino = partes.next().ok_or("línea vacía")?;
    let mut solo_pq = false;
    for p in partes {
        match p {
            "pq" => solo_pq = true,
            _ => return Err("opción desconocida (sólo «pq»)"),
        }
    }
    let (host, puerto) = match destino.rsplit_once(':') {
        Some((h, p)) => (h, p.parse::<u16>().map_err(|_| "puerto inválido")?),
        None => (destino, 443),
    };
    if host.is_empty() || puerto == 0 {
        return Err("destino inválido");
    }
    Ok(Peticion { host: String::from(host), puerto, solo_pq })
}

fn b64(c: u8) -> Option<u8> {
    match c {
        b'A'..=b'Z' => Some(c - b'A'),
        b'a'..=b'z' => Some(c - b'a' + 26),
        b'0'..=b'9' => Some(c - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

/// Los certificados (DER) de un fichero PEM. Ignora lo que no sea
/// `CERTIFICATE`; un bloque mal codificado es error.
pub fn certificados_pem(pem: &[u8]) -> Result<Vec<Vec<u8>>, &'static str> {
    let texto = core::str::from_utf8(pem).map_err(|_| "PEM no es texto")?;
    let mut out = Vec::new();
    let mut dentro = false;
    let mut bits: u32 = 0;
    let mut nbits = 0u32;
    let mut der = Vec::new();
    for linea in texto.lines() {
        let linea = linea.trim();
        if linea == "-----BEGIN CERTIFICATE-----" {
            dentro = true;
            der = Vec::new();
            bits = 0;
            nbits = 0;
            continue;
        }
        if linea == "-----END CERTIFICATE-----" {
            if !dentro {
                return Err("END sin BEGIN");
            }
            dentro = false;
            out.push(core::mem::take(&mut der));
            continue;
        }
        if !dentro {
            continue;
        }
        for &c in linea.as_bytes() {
            if c == b'=' {
                break;
            }
            let v = b64(c).ok_or("base64 inválido en el PEM")?;
            bits = (bits << 6) | v as u32;
            nbits += 6;
            if nbits >= 8 {
                nbits -= 8;
                der.push((bits >> nbits) as u8);
                bits &= (1 << nbits) - 1;
            }
        }
    }
    if dentro {
        return Err("certificado PEM sin END");
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn peticiones() {
        assert_eq!(
            leer_peticion("example.com"),
            Ok(Peticion { host: "example.com".into(), puerto: 443, solo_pq: false })
        );
        assert_eq!(
            leer_peticion("10.0.2.2:4433 pq\r"),
            Ok(Peticion { host: "10.0.2.2".into(), puerto: 4433, solo_pq: true })
        );
        assert!(leer_peticion("").is_err());
        assert!(leer_peticion("h:0").is_err());
        assert!(leer_peticion("h:x").is_err());
        assert!(leer_peticion("h otra").is_err());
    }

    #[test]
    fn pem() {
        let pem = b"basura\n-----BEGIN CERTIFICATE-----\nAAEC\nAw==\n-----END CERTIFICATE-----\n\
-----BEGIN CERTIFICATE-----\n/w==\n-----END CERTIFICATE-----\n";
        assert_eq!(certificados_pem(pem).unwrap(), [alloc::vec![0, 1, 2, 3], alloc::vec![255]]);
        assert!(certificados_pem(b"-----BEGIN CERTIFICATE-----\nAA").is_err());
    }
}
