//! Native EFI publication contract. No disk capability is granted here.
//! The caller owns an exclusive, certified file and has independently
//! accredited the power-loss failure unit and durable flush.
use alloc::vec::Vec;
use super::{bootrec::{BootLayout, BootPublication, BootRecord, Decision, NATIVE_SLOT_SIZE},
    journal::Journal, reconcile::{reconcile, EstadoEsp, EstadoJournal, Recuperacion}};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PublishError { Geometry, Decision, Journal, Sequence, Changed, Read, Write, Flush, Verify, Uncertain }

/// An intentionally narrow initial scope: finish a terminal journal whose
/// corresponding EFI decision was not published. No new transaction,
/// rescue request, floor raise, arbitrary replacement or state skip.
pub struct TerminalPublication {
    before: Vec<u8>,
    publication: BootPublication,
}
impl TerminalPublication {
    pub fn prepare(before: &[u8], journal: &Journal, start_bytes: u64,
                   certified_failure_unit: u64) -> Result<Self, PublishError> {
        if !BootLayout::Native.independent_slots(start_bytes, certified_failure_unit)
            || start_bytes % 4096 != 0 {
            return Err(PublishError::Geometry);
        }
        let current = BootRecord::pick_layout(BootLayout::Native, before)
            .map_err(|_| PublishError::Decision)?;
        journal.validate_native().map_err(|_| PublishError::Journal)?;
        if journal.id != current.id || current.dir != journal.id.dir()
            || journal.version_nueva != current.version_nueva
            || journal.version_anterior != current.version_anterior {
            return Err(PublishError::Journal);
        }
        let decision = match reconcile(&EstadoEsp::Registro(current.clone()), &EstadoJournal::Diario(journal.clone())) {
            Recuperacion::CompletarConfirmacion(_) if journal.estado == super::TxnState::Confirmado
                && current.decision == Decision::Probando => Decision::Confirmado,
            Recuperacion::CompletarReversion(_) if journal.estado == super::TxnState::Revertido
                && matches!(current.decision, Decision::Armado | Decision::Probando | Decision::Revertir | Decision::Confirmado)
                => Decision::Revertido,
            _ => return Err(PublishError::Decision),
        };
        let mut next = current;
        next.decision = decision;
        next.seq = next.seq.checked_add(1).filter(|n| *n < u64::MAX).ok_or(PublishError::Sequence)?;
        let bytes = next.format_layout(BootLayout::Native).map_err(|_| PublishError::Decision)?;
        let publication = BootPublication::prepare(before, next.ranura()*NATIVE_SLOT_SIZE, &bytes)
            .map_err(|_| PublishError::Decision)?;
        Ok(Self { before: before.to_vec(), publication })
    }
}

/// Only a whole decision image can be read, and only one fixed 4 KiB
/// physical slot can be written. Implementations must not expose arbitrary
/// LBA I/O, and must enforce their own exclusive ownership of the file.
pub trait DecisionIo {
    fn read_image(&mut self) -> Result<Vec<u8>, ()>;
    fn write_slot(&mut self, index: usize, bytes: &[u8; NATIVE_SLOT_SIZE]) -> Result<(), ()>;
    fn flush(&mut self) -> Result<(), ()>;
}

/// Must live for the complete exclusive writer session, never reset after
/// an uncertain write. A fresh boot must reconcile the durable image.
#[derive(Default)]
pub struct Session { uncertain: bool }
impl Session {
    pub fn uncertain(&self) -> bool { self.uncertain }
    pub fn publish(&mut self, plan: &TerminalPublication, io: &mut impl DecisionIo) -> Result<(), PublishError> {
        if self.uncertain { return Err(PublishError::Uncertain); }
        let before = io.read_image().map_err(|_| PublishError::Read)?;
        if before != plan.before { return Err(PublishError::Changed); }
        let slot: &[u8; NATIVE_SLOT_SIZE] = plan.publication.slot().try_into().map_err(|_| PublishError::Geometry)?;
        let index = plan.publication.offset()/NATIVE_SLOT_SIZE;
        // Errors may mean that the medium changed despite the error.
        self.uncertain = true;
        io.write_slot(index, slot).map_err(|_| PublishError::Write)?;
        io.flush().map_err(|_| PublishError::Flush)?;
        let after = io.read_image().map_err(|_| PublishError::Read)?;
        plan.publication.verify(&after).map_err(|_| PublishError::Verify)?;
        self.uncertain = false;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::txn::{TxnId, TxnState, journal::Contenido};
    struct Disk { image: Vec<u8>, writes: usize, fail: u8 }
    impl DecisionIo for Disk {
        fn read_image(&mut self) -> Result<Vec<u8>, ()> { Ok(self.image.clone()) }
        fn write_slot(&mut self,index:usize,bytes:&[u8;NATIVE_SLOT_SIZE])->Result<(),()> {
            self.writes += 1;
            let at=index*NATIVE_SLOT_SIZE;
            self.image[at..at+NATIVE_SLOT_SIZE].copy_from_slice(bytes);
            if self.fail==1 { return Err(()); }
            if self.fail==3 { self.image[0]^=1; }
            Ok(())
        }
        fn flush(&mut self)->Result<(),()> { if self.fail==2 {Err(())} else {Ok(())} }
    }
    fn fixture()->(Disk,Journal) {
        let id=TxnId::from_manifest(b"terminal publication");
        let rec=BootRecord::nuevo(Decision::Probando,id,"1.1.0","1.0.0",1);
        let mut image=alloc::vec![0;BootLayout::Native.size()];
        image[NATIVE_SLOT_SIZE..2*NATIVE_SLOT_SIZE].copy_from_slice(&rec.format_layout(BootLayout::Native).unwrap());
        let mut journal=Journal::nuevo(id,"1.1.0","1.0.0");
        journal.estado=TxnState::Confirmado;
        journal.seq=5;
        journal.kernel_nuevo=Some(Contenido{size:1,hash:"a".repeat(64)});
        (Disk{image,writes:0,fail:0},journal)
    }
    #[test]
    fn only_terminal_evidence_and_native_alignment_authorize_plan() {
        let (mut disk,mut j)=fixture();
        assert!(TerminalPublication::prepare(&disk.image,&j,512,512).is_err());
        assert!(TerminalPublication::prepare(&disk.image,&j,4096,8192).is_err());
        j.estado=TxnState::Probando;
        assert!(TerminalPublication::prepare(&disk.image,&j,4096,4096).is_err());
        j.estado=TxnState::Confirmado;
        let plan=TerminalPublication::prepare(&disk.image,&j,4096,4096).unwrap();
        let mut session=Session::default();
        session.publish(&plan,&mut disk).unwrap();
        assert_eq!(disk.writes,1);
        assert_eq!(BootRecord::pick_layout(BootLayout::Native,&disk.image).unwrap().decision,Decision::Confirmado);
        assert_eq!(session.publish(&plan,&mut disk),Err(PublishError::Changed));
        assert_eq!(disk.writes,1);
    }
    #[test]
    fn any_uncertain_write_flush_or_collateral_change_fences_retry() {
        for fail in 1..=3 {
            let (mut disk,j)=fixture();
            let plan=TerminalPublication::prepare(&disk.image,&j,4096,4096).unwrap();
            disk.fail=fail;
            let mut session=Session::default();
            assert!(session.publish(&plan,&mut disk).is_err());
            assert!(session.uncertain());
            disk.fail=0;
            assert_eq!(session.publish(&plan,&mut disk),Err(PublishError::Uncertain));
            assert_eq!(disk.writes,1);
        }
    }
}
