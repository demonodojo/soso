//! Claves: la identidad de esta máquina y las públicas en texto.
//!
//! La identidad son dos semillas, una por algoritmo: `ssh-mldsa-65`
//! (postcuántica, para otro soso) y `ssh-ed25519` (para lo demás).

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use sunset::SignKey;

pub const ED25519: &str = "ssh-ed25519";
pub const MLDSA65: &str = "ssh-mldsa-65";
const CABECERA: &str = "soso-ssh-id 1";

pub struct Identidad {
    ed: [u8; 32],
    pq: [u8; 32],
}

impl Identidad {
    /// A partir de 64 bytes al azar.
    pub fn nueva(azar: &[u8; 64]) -> Self {
        let (ed, pq) = azar.split_at(32);
        Self { ed: ed.try_into().unwrap(), pq: pq.try_into().unwrap() }
    }

    pub fn leer(texto: &str) -> Option<Self> {
        let mut lineas = texto.lines();
        if lineas.next()? != CABECERA { return None; }
        let hex = lineas.next()?;
        if lineas.next().is_some() || hex.len() != 128 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) { return None; }
        let mut azar = [0; 64];
        for (i, b) in azar.iter_mut().enumerate() { *b = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).ok()?; }
        Some(Self::nueva(&azar))
    }

    pub fn escribir(&self) -> String {
        let mut out = format!("{CABECERA}\n");
        for b in self.ed.iter().chain(&self.pq) { out.push_str(&format!("{b:02x}")); }
        out.push('\n');
        out
    }

    /// En el orden en que se ofrecen: primero la postcuántica.
    pub fn claves(&self) -> Vec<SignKey> {
        alloc::vec![
            SignKey::mldsa65_from_seed(&self.pq),
            SignKey::Ed25519(ed25519_dalek::SigningKey::from_bytes(&self.ed)),
        ]
    }

    pub fn publicas(&self) -> Vec<Publica> {
        self.claves().iter().filter_map(|k| Publica::de_cable(&cable(&k.pubkey())?)).collect()
    }
}

/// Una clave tal como viaja por la red: es lo que se compara y se resume.
pub fn cable(clave: &sunset::PubKey) -> Option<Vec<u8>> {
    let mut out = alloc::vec![0; 4096];
    let n = sunset::sshwire::write_ssh(&mut out, clave).ok()?;
    out.truncate(n);
    Some(out)
}

/// `SHA256:…`, como la enseña OpenSSH.
pub fn huella(cable: &[u8]) -> String {
    use sha2::Digest as _;
    format!("SHA256:{}", crate::base64::codificar(&sha2::Sha256::digest(cable), false))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Publica {
    pub tipo: &'static str,
    /// Sin envoltorio: 32 bytes o 1952. Así las guarda el servidor de soso.
    pub cruda: Vec<u8>,
}

impl Publica {
    fn de_cable(cable: &[u8]) -> Option<Self> {
        fn cadena(b: &[u8]) -> Option<(&[u8], &[u8])> {
            let (n, resto) = b.split_first_chunk::<4>()?;
            resto.split_at_checked(u32::from_be_bytes(*n) as usize)
        }
        let (tipo, resto) = cadena(cable)?;
        let (cruda, resto) = cadena(resto)?;
        let (tipo, largo) = match tipo {
            t if t == ED25519.as_bytes() => (ED25519, 32),
            t if t == MLDSA65.as_bytes() => (MLDSA65, 1952),
            _ => return None,
        };
        (resto.is_empty() && cruda.len() == largo).then(|| Self { tipo, cruda: cruda.to_vec() })
    }

    pub fn cable(&self) -> Vec<u8> {
        let mut out = Vec::new();
        for c in [self.tipo.as_bytes(), &self.cruda] {
            out.extend_from_slice(&(c.len() as u32).to_be_bytes());
            out.extend_from_slice(c);
        }
        out
    }

    /// `tipo base64 [comentario]`, la línea de un `.pub` de OpenSSH.
    pub fn leer(linea: &str) -> Option<Self> {
        let mut p = linea.split_ascii_whitespace();
        let (tipo, b64) = (p.next()?, p.next()?);
        let clave = Self::de_cable(&crate::base64::descodificar(b64)?)?;
        (clave.tipo == tipo).then_some(clave)
    }

    pub fn linea(&self) -> String {
        format!("{} {} soso", self.tipo, crate::base64::codificar(&self.cable(), true))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn la_identidad_va_y_vuelve() {
        let azar: [u8; 64] = core::array::from_fn(|i| i as u8);
        let id = Identidad::nueva(&azar);
        let otra = Identidad::leer(&id.escribir()).unwrap();
        assert_eq!(id.publicas(), otra.publicas());
        assert_eq!(id.publicas().iter().map(|p| (p.tipo, p.cruda.len())).collect::<Vec<_>>(), [(MLDSA65, 1952), (ED25519, 32)]);
        let t = id.escribir();
        for malo in [&t[1..], &t[..t.len() - 3], &format!("{t}x"), &t.replace("00", "zz"), ""] { assert!(Identidad::leer(malo).is_none()); }
    }

    #[test]
    fn publicas_en_formato_openssh() {
        // `ssh-keygen -t ed25519` de una clave de prueba, y su huella con `-l`.
        let l = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIAABAgMEBQYHCAkKCwwNDg8QERITFBUWFxgZGhscHR4f alguien@casa";
        let p = Publica::leer(l).unwrap();
        assert_eq!(p.cruda, core::array::from_fn::<u8, 32, _>(|i| i as u8));
        for q in Identidad::nueva(&[7; 64]).publicas() { assert_eq!(Publica::leer(&q.linea()), Some(q)); }
        for malo in ["", "ssh-ed25519", "ssh-rsa AAAA", &l.replacen("ssh-ed25519", MLDSA65, 1), &l.replace("AAAAIAAB", "AAAAHAAB")] {
            assert_eq!(Publica::leer(malo), None, "{malo}");
        }
    }
}
