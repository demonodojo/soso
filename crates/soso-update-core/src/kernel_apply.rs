//! Lógica compartida de aplicación/reversión del kernel (tests + shim).

use alloc::string::String;

use crate::hash::decode_hex_sha256;
use crate::kernel_meta::{KernelMeta, KernelPhase, MetaError};
use crate::mailbox::{Mailbox, MailboxCmd};

/// Qué hacer al arrancar si el apply se cortó entre fases.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AfterInterrupt {
    RecoverBackup,
    /// Meta `Probando` pero el buzón sigue en KERNEL/Idle: no reaplicar.
    CompleteProbandoMailbox { version: alloc::string::String },
    ContinueMailbox,
}

/// Corte entre meta `Probando` y el buzón: completar el buzón, no volver a aplicar.
pub fn after_interrupt(meta: &KernelMeta, mb: &Mailbox) -> AfterInterrupt {
    if meta.needs_recovery() {
        return AfterInterrupt::RecoverBackup;
    }
    if meta.phase == KernelPhase::Probando {
        match &mb.cmd {
            MailboxCmd::Kernel { .. } | MailboxCmd::Idle => {
                return AfterInterrupt::CompleteProbandoMailbox {
                    version: meta.version.clone(),
                };
            }
            MailboxCmd::Probando { .. }
            | MailboxCmd::Ok { .. }
            | MailboxCmd::Revertir
            | MailboxCmd::Revertido { .. } => {}
        }
    }
    AfterInterrupt::ContinueMailbox
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApplyError {
    InvalidSize,
    HashMismatch,
    Meta(MetaError),
}

/// Verifica que el hueco contiene el kernel nuevo esperado.
pub fn verify_staged_kernel(data: &[u8], size: u64, hash_hex: &str) -> Result<(), ApplyError> {
    if size == 0 || data.len() < size as usize {
        return Err(ApplyError::InvalidSize);
    }
    let expect = decode_hex_sha256(hash_hex).ok_or(ApplyError::HashMismatch)?;
    if sha256_eq(data, size, &expect) {
        Ok(())
    } else {
        Err(ApplyError::HashMismatch)
    }
}

fn sha256_eq(data: &[u8], size: u64, expect: &[u8; 32]) -> bool {
    let slice = &data[..size as usize];
    crate::hash::sha256(slice) == *expect
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApplyPlan {
    pub backup: alloc::vec::Vec<u8>,
    pub backup_size: u64,
    pub backup_hash: alloc::string::String,
    pub new_kernel: alloc::vec::Vec<u8>,
    pub meta_after_backup: KernelMeta,
    pub meta_probando: KernelMeta,
}

/// Calcula backup y metadatos antes de tocar la ESP (banco host / simulación).
pub fn plan_apply(
    old_kernel: &[u8],
    staged: &[u8],
    size: u64,
    hash_hex: &str,
    version: &str,
) -> Result<ApplyPlan, ApplyError> {
    verify_staged_kernel(staged, size, hash_hex)?;
    let (backup_size, backup_hash) = crate::kernel_meta::backup_digest(old_kernel);
    let mut meta = KernelMeta::staged(version, size, hash_hex);
    meta.phase = KernelPhase::BackupReady;
    meta.backup_size = backup_size;
    meta.backup_hash = backup_hash.clone();
    let mut probando = meta.clone();
    probando.phase = KernelPhase::Probando;
    Ok(ApplyPlan {
        backup: old_kernel.to_vec(),
        backup_size,
        backup_hash,
        new_kernel: staged[..size as usize].to_vec(),
        meta_after_backup: meta,
        meta_probando: probando,
    })
}

pub fn restore_from_slot(slot: &[u8], meta: &KernelMeta) -> Result<alloc::vec::Vec<u8>, ApplyError> {
    meta.verify_backup(slot).map(|s| s.to_vec()).map_err(ApplyError::Meta)
}

/// Longitud exacta de un ELF64 a partir de su cabecera, sin fiarse de los ceros
/// del final: la tabla de secciones **acaba** en ceros, así que recortarlos deja
/// un kernel que el cargador no puede leer. `head` puede ser sólo el principio
/// del fichero; `cap` es lo que cabe en el hueco.
pub fn elf_len(head: &[u8], cap: u64) -> Option<u64> {
    let u = |o: usize, n: usize| -> Option<u64> {
        let b = head.get(o..o.checked_add(n)?)?;
        Some(b.iter().rev().fold(0u64, |a, x| a << 8 | u64::from(*x)))
    };
    // ELF64 little-endian.
    if head.get(..6)? != b"\x7fELF\x02\x01" {
        return None;
    }
    let (phoff, shoff) = (u(32, 8)?, u(40, 8)?);
    let (phsz, phn, shsz, shn) = (u(54, 2)?, u(56, 2)?, u(58, 2)?, u(60, 2)?);
    if phn == 0 || phsz < 56 || (shn > 0 && shsz < 64) {
        return None;
    }
    let mut fin = phoff.checked_add(phsz * phn)?;
    for i in 0..phn {
        let p = usize::try_from(phoff.checked_add(i * phsz)?).ok()?;
        fin = fin.max(u(p.checked_add(8)?, 8)?.checked_add(u(p.checked_add(32)?, 8)?)?);
    }
    if shn > 0 {
        fin = fin.max(shoff.checked_add(shsz * shn)?);
    }
    (fin <= cap).then_some(fin)
}

/// Qué hacer con el kernel al deshacer una operación.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VueltaKernel {
    /// La operación no cambió el kernel: el que hay es el bueno.
    SinCambios,
    /// Aún no se ha instalado: basta con retirar la petición. El hueco guarda
    /// el kernel **nuevo**, y pedir la vuelta atrás lo instalaría.
    Cancelar,
    /// Pedir la vuelta atrás con esta meta escrita, que identifica la copia.
    Restaurar(KernelMeta),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SinCopiaKernel {
    /// En el hueco no hay un kernel reconocible.
    Ilegible,
    /// Hay uno, pero no es el de la versión a la que se quiere volver.
    OtroKernel,
}

/// Decide la vuelta atrás del kernel. `nuevo` y `anterior` son los hashes que
/// anotó el diario de la operación (`anterior` puede no constar). `copia` lee
/// los primeros `n` bytes del hueco.
///
/// La meta puede haber perdido la identidad de la copia —los shims antiguos la
/// borran al confirmar—; entonces se rehace desde los bytes, porque sin ella
/// esos shims calculan mal el tamaño.
pub fn plan_vuelta(
    nuevo: Option<&str>,
    anterior: Option<&str>,
    meta: &KernelMeta,
    cap: u64,
    mut copia: impl FnMut(u64) -> Option<alloc::vec::Vec<u8>>,
) -> Result<VueltaKernel, SinCopiaKernel> {
    if anterior.is_some() && anterior == nuevo {
        return Ok(VueltaKernel::SinCambios);
    }
    if meta.phase == KernelPhase::Staged {
        return Ok(VueltaKernel::Cancelar);
    }
    // La copia de la meta tiene que ser la que dice la meta.
    let identificada = meta.backup_size > 0 && meta.backup_size <= cap;
    let (mut size, mut hash) = (0, String::new());
    if identificada {
        size = meta.backup_size;
        hash = crate::hash::hex_sha256(&copia(size).ok_or(SinCopiaKernel::Ilegible)?);
        if hash != meta.backup_hash {
            return Err(SinCopiaKernel::OtroKernel);
        }
    }
    // Sin meta, o con el fichero relleno de ceros como lo deja la imagen live:
    // manda la longitud del ELF.
    if !identificada || anterior.is_some_and(|a| a != hash) {
        let head = copia(4096.min(cap)).ok_or(SinCopiaKernel::Ilegible)?;
        size = elf_len(&head, cap).ok_or(SinCopiaKernel::Ilegible)?;
        hash = crate::hash::hex_sha256(&copia(size).ok_or(SinCopiaKernel::Ilegible)?);
        if anterior.is_some_and(|a| a != hash) {
            return Err(SinCopiaKernel::OtroKernel);
        }
    }
    let mut meta = meta.clone();
    meta.backup_size = size;
    meta.backup_hash = hash;
    Ok(VueltaKernel::Restaurar(meta))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// ELF mínimo con un segmento y una tabla de secciones que acaba en ceros.
    fn elf(relleno: u8) -> alloc::vec::Vec<u8> {
        let mut e = vec![0u8; 64 + 56 + 100 + 2 * 64];
        e[..6].copy_from_slice(b"\x7fELF\x02\x01");
        e[32] = 64;
        e[40] = 220;
        e[54] = 56;
        e[56] = 1;
        e[58] = 64;
        e[60] = 2;
        e[64 + 8] = 120;
        e[64 + 32] = 100;
        e[120..220].fill(relleno);
        e
    }
    fn hueco(k: &[u8]) -> alloc::vec::Vec<u8> {
        let mut s = k.to_vec();
        s.resize(8192, 0);
        s
    }
    fn plan(n: Option<&str>, a: Option<&str>, m: &KernelMeta, s: &[u8])
        -> Result<VueltaKernel, SinCopiaKernel> {
        plan_vuelta(n, a, m, s.len() as u64, |l| s.get(..l as usize).map(|x| x.to_vec()))
    }

    #[test]
    fn elf_len_conserva_los_ceros_finales() {
        let k = elf(7);
        assert_eq!(&k[k.len() - 15..], &[0; 15]);
        let s = hueco(&k);
        assert_eq!(elf_len(&s, s.len() as u64), Some(k.len() as u64));
        assert_eq!(elf_len(&s[..200], s.len() as u64), Some(k.len() as u64));
        assert_eq!(elf_len(&s, 100), None);
        assert_eq!(elf_len(&[0; 4096], 8192), None);
    }

    #[test]
    fn vuelta_rehace_la_identidad_perdida() {
        let k = elf(7);
        let h = hex_sha256(&k);
        let VueltaKernel::Restaurar(m) =
            plan(Some("otro"), Some(&h), &KernelMeta::idle(), &hueco(&k)).unwrap()
        else { panic!() };
        assert_eq!((m.backup_size, &m.backup_hash), (k.len() as u64, &h));
        assert_eq!(m.verify_backup(&hueco(&k)).unwrap(), &k[..]);
        // La live guarda el kernel relleno de ceros: vale, pero se restaura exacto.
        let mut relleno = KernelMeta::idle();
        relleno.backup_size = 8192;
        relleno.backup_hash = hex_sha256(&hueco(&k));
        assert_eq!(plan(Some("otro"), Some(&h), &relleno, &hueco(&k)),
            Ok(VueltaKernel::Restaurar(m.clone())));
        // Sin constancia del hash anterior sirve la que dé el propio ELF.
        assert_eq!(plan(Some("otro"), None, &KernelMeta::idle(), &hueco(&k)),
            Ok(VueltaKernel::Restaurar(m)));
    }

    #[test]
    fn vuelta_no_toca_el_kernel_si_no_cambio_o_no_se_instalo() {
        let s = hueco(&elf(7));
        assert_eq!(plan(Some("x"), Some("x"), &KernelMeta::idle(), &s),
            Ok(VueltaKernel::SinCambios));
        let m = KernelMeta::staged("0.5.1", 1, &"a".repeat(64));
        assert_eq!(plan(Some("x"), Some("y"), &m, &s), Ok(VueltaKernel::Cancelar));
    }

    #[test]
    fn vuelta_rechaza_una_copia_que_no_es() {
        let s = hueco(&elf(7));
        assert_eq!(plan(Some("x"), Some(&hex_sha256(&elf(8))), &KernelMeta::idle(), &s),
            Err(SinCopiaKernel::OtroKernel));
        assert_eq!(plan(Some("x"), Some("y"), &KernelMeta::idle(), &[0; 8192]),
            Err(SinCopiaKernel::Ilegible));
        let mut m = KernelMeta::idle();
        m.backup_size = elf(7).len() as u64;
        m.backup_hash = "b".repeat(64);
        assert_eq!(plan(Some("x"), None, &m, &s), Err(SinCopiaKernel::OtroKernel));
    }

    #[test]
    fn la_meta_cerrada_conserva_la_copia_y_su_operacion() {
        let mut m = KernelMeta::staged("0.5.1", 10, &"a".repeat(64));
        m.phase = KernelPhase::Probando;
        m.backup_size = 8;
        m.backup_hash = "b".repeat(64);
        let c = m.cerrada();
        assert!(c.copia_de("0.5.1") && !c.copia_de("0.5.2"));
        assert!(!c.needs_recovery());
        assert_eq!(after_interrupt(&c, &Mailbox::default()), AfterInterrupt::ContinueMailbox);
        let texto = c.format();
        assert_eq!(KernelMeta::parse(core::str::from_utf8(&texto).unwrap()).unwrap(), c);
        assert_eq!(KernelMeta::idle().cerrada(), KernelMeta::idle());
    }
    use crate::hash::hex_sha256;

    #[test]
    fn plan_and_restore_short_kernel_with_zeros() {
        let old = vec![0u8; 2048];
        let new = b"new-kernel-image".to_vec();
        let hash = hex_sha256(&new);
        let plan = plan_apply(&old, &new, new.len() as u64, &hash, "0.2.3").unwrap();
        assert_eq!(plan.backup_size, 2048);
        let mut slot = plan.backup.clone();
        slot.extend_from_slice(&[0u8; 1024]);
        let restored = restore_from_slot(&slot, &plan.meta_after_backup).unwrap();
        assert_eq!(restored, old);
    }

    #[test]
    fn reject_staged_hash_mismatch() {
        let old = b"old".to_vec();
        let new = b"new".to_vec();
        let err = plan_apply(&old, &new, new.len() as u64, &"f".repeat(64), "0.2.3");
        assert_eq!(err, Err(ApplyError::HashMismatch));
    }

    #[test]
    fn cut_probando_before_mailbox_completes_mailbox() {
        let mut meta = KernelMeta::staged("0.2.9", 10, &"a".repeat(64));
        meta.phase = KernelPhase::Probando;
        meta.backup_size = 8;
        meta.backup_hash = "b".repeat(64);
        let mb = Mailbox {
            cmd: MailboxCmd::Kernel {
                size: 10,
                hash: "a".repeat(64),
                version: "0.2.9".into(),
            },
        };
        assert_eq!(
            after_interrupt(&meta, &mb),
            AfterInterrupt::CompleteProbandoMailbox {
                version: "0.2.9".into()
            }
        );
        let idle = Mailbox::default();
        assert!(matches!(
            after_interrupt(&meta, &idle),
            AfterInterrupt::CompleteProbandoMailbox { .. }
        ));
        let ya = Mailbox {
            cmd: MailboxCmd::Probando {
                version: "0.2.9".into(),
            },
        };
        assert_eq!(after_interrupt(&meta, &ya), AfterInterrupt::ContinueMailbox);
    }

    #[test]
    fn applying_still_recovers_backup() {
        let mut meta = KernelMeta::staged("0.2.9", 10, &"a".repeat(64));
        meta.phase = KernelPhase::Applying;
        meta.backup_size = 8;
        meta.backup_hash = "b".repeat(64);
        assert_eq!(
            after_interrupt(&meta, &Mailbox::default()),
            AfterInterrupt::RecoverBackup
        );
    }
}
