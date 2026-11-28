//! AML sintético con batería, cargador y EC, para las pruebas (host y QEMU).
//!
//! Equivale a este ASL (no hay `iasl` en la máquina de desarrollo, así que se
//! codifica a mano):
//!
//! ```text
//! Scope (\_SB) {
//!   Device (EC0) {
//!     Name (_HID, EisaId ("PNP0C09"))
//!     Name (ECOK, 0)
//!     Method (_REG, 2) { If (LEqual (Arg0, 3)) { Store (Arg1, ECOK) } }
//!     OperationRegion (ERAM, EmbeddedControl, 0, 0xFF)
//!     Field (ERAM, ByteAcc, NoLock, Preserve) {
//!       Offset (0x10), BSTA, 8, ADPT, 8, BRAT, 16, BREM, 16, BVOL, 16,
//!       BFUL, 16, BDES, 16
//!     }
//!   }
//!   Device (BAT0) {
//!     Name (_HID, EisaId ("PNP0C0A"))
//!     Method (_STA) { Return (0x1F) }
//!     Name (PBIF, Package (13) { 1, 5600, 4800, 1, 15400, 0, 0, 1, 1, "M", "S", "LION", "soso" })
//!     Method (_BIF) {
//!       If (\_SB.EC0.ECOK) {
//!         Store (\_SB.EC0.BDES, Index (PBIF, 1))
//!         Store (\_SB.EC0.BFUL, Index (PBIF, 2))
//!       }
//!       Return (PBIF)
//!     }
//!     Name (PBST, Package (4) { 1, 1500, 3000, 16000 })
//!     Method (_BST) {
//!       If (\_SB.EC0.ECOK) {
//!         Store (\_SB.EC0.BSTA, Index (PBST, 0))
//!         Store (\_SB.EC0.BRAT, Index (PBST, 1))
//!         Store (\_SB.EC0.BREM, Index (PBST, 2))
//!         Store (\_SB.EC0.BVOL, Index (PBST, 3))
//!       }
//!       Return (PBST)
//!     }
//!   }
//!   Device (ADP0) {
//!     Name (_HID, "ACPI0003")
//!     Method (_PSR) { Return (\_SB.EC0.ADPT) }
//!   }
//! }
//! ```
//!
//! Las unidades son mA/mAh (como el MSI de desarrollo). `EC_BASE` es donde
//! empiezan los campos en el EC. Sin EC (QEMU no tiene) `_BIF` y `_BST` dan
//! sus valores fijos: descargando, 3000 de 4800 mAh, 1500 mA, 16 V (62 %).

use alloc::vec::Vec;

pub const EC_BASE: usize = 0x10;

fn pkg_len(cuerpo_len: usize) -> Vec<u8> {
    // El PkgLength cuenta sus propios bytes.
    for n in 1..=4usize {
        let total = cuerpo_len + n;
        let cabe = match n {
            1 => total < 0x40,
            2 => total < 0x1000,
            3 => total < 0x10_0000,
            _ => true,
        };
        if cabe {
            if n == 1 {
                return alloc::vec![total as u8];
            }
            let mut v = alloc::vec![(((n - 1) as u8) << 6) | (total & 0xF) as u8];
            let mut r = total >> 4;
            for _ in 1..n {
                v.push(r as u8);
                r >>= 8;
            }
            return v;
        }
    }
    unreachable!()
}

fn con_pkg(op: &[u8], cuerpo: &[u8]) -> Vec<u8> {
    let mut v = op.to_vec();
    v.extend(pkg_len(cuerpo.len()));
    v.extend_from_slice(cuerpo);
    v
}

fn cat(partes: &[&[u8]]) -> Vec<u8> {
    partes.concat()
}

fn entero(x: u64) -> Vec<u8> {
    match x {
        0 => alloc::vec![0x00],
        1 => alloc::vec![0x01],
        2..=0xFF => alloc::vec![0x0A, x as u8],
        0x100..=0xFFFF => cat(&[&[0x0B], &(x as u16).to_le_bytes()]),
        _ => cat(&[&[0x0C], &(x as u32).to_le_bytes()]),
    }
}

fn cadena(s: &str) -> Vec<u8> {
    cat(&[&[0x0D], s.as_bytes(), &[0]])
}

fn nombre(seg: &[u8; 4], valor: &[u8]) -> Vec<u8> {
    cat(&[&[0x08], seg, valor])
}

fn metodo(seg: &[u8; 4], args: u8, cuerpo: &[u8]) -> Vec<u8> {
    con_pkg(&[0x14], &cat(&[seg, &[args], cuerpo]))
}

fn dispositivo(seg: &[u8; 4], cuerpo: &[u8]) -> Vec<u8> {
    con_pkg(&[0x5B, 0x82], &cat(&[seg, cuerpo]))
}

fn paquete(elems: &[Vec<u8>]) -> Vec<u8> {
    let mut c = alloc::vec![elems.len() as u8];
    for e in elems {
        c.extend(e);
    }
    con_pkg(&[0x12], &c)
}

fn retorna(x: &[u8]) -> Vec<u8> {
    cat(&[&[0xA4], x])
}

/// `\_SB.EC0.XXXX` como cadena de nombre absoluta.
fn ec(seg: &[u8; 4]) -> Vec<u8> {
    cat(&[&[0x5C, 0x2F, 0x03], b"_SB_EC0_", seg])
}

/// `Store (origen, Index (paquete, i))`.
fn guardar_en(origen: &[u8], paq: &[u8; 4], i: u64) -> Vec<u8> {
    cat(&[&[0x70], origen, &[0x88], paq, &entero(i), &[0x00]])
}

fn campo(seg: &[u8; 4], bits: usize) -> Vec<u8> {
    cat(&[seg, &pkg_len_bits(bits)])
}

/// En una FieldList el PkgLength es un número de bits y no se cuenta a sí mismo.
fn pkg_len_bits(bits: usize) -> Vec<u8> {
    if bits < 0x40 {
        alloc::vec![bits as u8]
    } else {
        alloc::vec![0x40 | (bits & 0xF) as u8, (bits >> 4) as u8]
    }
}

/// El cuerpo AML (sin cabecera) de la SSDT sintética.
pub fn aml() -> Vec<u8> {
    let eisa = |id: &[u8; 7]| cat(&[&[0x0C], &(crate::eisa_id(id) as u32).to_le_bytes()]);

    let campos = cat(&[
        &[0x00],
        &pkg_len_bits(EC_BASE * 8),
        &campo(b"BSTA", 8),
        &campo(b"ADPT", 8),
        &campo(b"BRAT", 16),
        &campo(b"BREM", 16),
        &campo(b"BVOL", 16),
        &campo(b"BFUL", 16),
        &campo(b"BDES", 16),
    ]);
    let ec0 = dispositivo(
        b"EC0_",
        &cat(&[
            &nombre(b"_HID", &eisa(b"PNP0C09")),
            &nombre(b"ECOK", &entero(0)),
            // If (LEqual (Arg0, 3)) { Store (Arg1, ECOK) }
            &metodo(
                b"_REG",
                2,
                &con_pkg(&[0xA0], &cat(&[&[0x93, 0x68], &entero(3), &[0x70, 0x69], b"ECOK"])),
            ),
            &cat(&[&[0x5B, 0x80], b"ERAM", &[0x03], &entero(0), &entero(0xFF)]),
            &con_pkg(&[0x5B, 0x81], &cat(&[b"ERAM", &[0x01], &campos])),
        ]),
    );

    let pbif = paquete(&[
        entero(1),
        entero(5600),
        entero(4800),
        entero(1),
        entero(15400),
        entero(0),
        entero(0),
        entero(1),
        entero(1),
        cadena("M"),
        cadena("S"),
        cadena("LION"),
        cadena("soso"),
    ]);
    let pbst = paquete(&[entero(1), entero(1500), entero(3000), entero(16000)]);
    let bat0 = dispositivo(
        b"BAT0",
        &cat(&[
            &nombre(b"_HID", &eisa(b"PNP0C0A")),
            &metodo(b"_STA", 0, &retorna(&entero(0x1F))),
            &nombre(b"PBIF", &pbif),
            &metodo(
                b"_BIF",
                0,
                &cat(&[
                    &con_pkg(
                        &[0xA0],
                        &cat(&[&ec(b"ECOK"), &guardar_en(&ec(b"BDES"), b"PBIF", 1), &guardar_en(&ec(b"BFUL"), b"PBIF", 2)]),
                    ),
                    &retorna(b"PBIF"),
                ]),
            ),
            &nombre(b"PBST", &pbst),
            &metodo(
                b"_BST",
                0,
                &cat(&[
                    &con_pkg(
                        &[0xA0],
                        &cat(&[
                            &ec(b"ECOK"),
                            &guardar_en(&ec(b"BSTA"), b"PBST", 0),
                            &guardar_en(&ec(b"BRAT"), b"PBST", 1),
                            &guardar_en(&ec(b"BREM"), b"PBST", 2),
                            &guardar_en(&ec(b"BVOL"), b"PBST", 3),
                        ]),
                    ),
                    &retorna(b"PBST"),
                ]),
            ),
        ]),
    );
    let adp0 = dispositivo(
        b"ADP0",
        &cat(&[&nombre(b"_HID", &cadena("ACPI0003")), &metodo(b"_PSR", 0, &retorna(&ec(b"ADPT")))]),
    );

    con_pkg(&[0x10], &cat(&[&[0x5C], b"_SB_", &ec0, &bat0, &adp0]))
}

/// La SSDT completa, con cabecera y suma, para `-acpitable file=…` de QEMU.
pub fn ssdt() -> Vec<u8> {
    let cuerpo = aml();
    let mut t = Vec::new();
    t.extend_from_slice(b"SSDT");
    t.extend_from_slice(&((36 + cuerpo.len()) as u32).to_le_bytes());
    t.push(2);
    t.push(0);
    t.extend_from_slice(b"SOSO  ");
    t.extend_from_slice(b"BATERIA ");
    t.extend_from_slice(&1u32.to_le_bytes());
    t.extend_from_slice(b"SOSO");
    t.extend_from_slice(&1u32.to_le_bytes());
    t.extend_from_slice(&cuerpo);
    let suma = t.iter().fold(0u8, |a, b| a.wrapping_add(*b));
    t[9] = 0u8.wrapping_sub(suma);
    t
}

/// Rellena un EC de 256 bytes con un estado concreto.
pub fn ec_con(estado: u8, adaptador: u8, tasa_ma: u16, restante_mah: u16, mv: u16, llena: u16, diseno: u16) -> [u8; 256] {
    let mut e = [0u8; 256];
    let b = EC_BASE;
    e[b] = estado;
    e[b + 1] = adaptador;
    e[b + 2..b + 4].copy_from_slice(&tasa_ma.to_le_bytes());
    e[b + 4..b + 6].copy_from_slice(&restante_mah.to_le_bytes());
    e[b + 6..b + 8].copy_from_slice(&mv.to_le_bytes());
    e[b + 8..b + 10].copy_from_slice(&llena.to_le_bytes());
    e[b + 10..b + 12].copy_from_slice(&diseno.to_le_bytes());
    e
}

/// AML de relleno del tamaño de una DSDT de portátil, para medir: `n`
/// dispositivos con `_HID`, `_STA`, un nombre y un método con algo de código,
/// más la batería de [`aml`] al final.
pub fn aml_grande(n: usize) -> Vec<u8> {
    let mut cuerpo = Vec::new();
    for k in 0..n {
        // D + tres cifras en base 36: hasta 46 656 nombres distintos.
        let c = |x: usize| b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ"[x % 36];
        let seg2 = [b'D', c(k / 1296), c(k / 36), c(k)];
        let codigo = cat(&[
            // If (LEqual (VALR, 3)) { Store (0x1234, VALR) } Return (VALR)
            &con_pkg(&[0xA0], &cat(&[&[0x93], b"VALR", &entero(3), &[0x70], &entero(0x1234), b"VALR"])),
            &con_pkg(&[0xA0], &cat(&[&[0x93], b"VALR", &entero(4), &[0x70], &entero(0x5678), b"VALR"])),
            &retorna(b"VALR"),
        ]);
        cuerpo.extend(dispositivo(
            &seg2,
            &cat(&[
                &nombre(b"_HID", &cat(&[&[0x0C], &(crate::eisa_id(b"PNP0C0F") as u32).to_le_bytes()])),
                &nombre(b"VALR", &entero(7)),
                &nombre(b"PKG0", &paquete(&[entero(1), entero(2), entero(0x10000), cadena("relleno")])),
                &metodo(b"_STA", 0, &retorna(&entero(0x0F))),
                &metodo(b"MET0", 1, &codigo),
                &metodo(b"MET1", 2, &codigo),
                &metodo(b"MET2", 0, &codigo),
            ]),
        ));
    }
    let mut v = con_pkg(&[0x10], &cat(&[&[0x5C], b"_SB_", &cuerpo]));
    v.extend(aml());
    v
}
