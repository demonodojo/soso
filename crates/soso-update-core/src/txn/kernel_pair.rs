//! Durable A2 kernel-pair state stored in SOSONXT.MET.
//!
//! The staged image and the retained image have different files. This record
//! binds both images to one transaction and uses four alternating 1 KiB slots
//! so a torn phase update cannot destroy the previous recovery state.
use alloc::{format,string::String,vec,vec::Vec};
use super::{bootrec::{BoundBootRecord,Decision},journal::Contenido,TxnId};
use crate::record::{self,RecordError};
pub const SLOT_SIZE:usize=4096;
pub const SLOTS:usize=4;

pub const MAGIC:&str="SOSO A2 kernel pair";
pub const FORMAT:u16=1;
pub const IMAGE_SIZE:usize=SLOT_SIZE*SLOTS;
pub const MAX_IMAGE_SIZE:u64=crate::UPD_KERNEL_SLOT_SIZE as u64;

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum Phase { Staged, BackupReady, Applying, Installed, Booted, Reverting, Restored, Confirmed }
impl Phase {
    fn as_str(self)->&'static str {
        match self {
            Self::Staged=>"staged",Self::BackupReady=>"backup-ready",Self::Applying=>"applying",
            Self::Installed=>"installed",Self::Booted=>"booted",Self::Reverting=>"reverting",
            Self::Restored=>"restored",Self::Confirmed=>"confirmed",
        }
    }
    fn parse(s:&str)->Option<Self> {
        Some(match s {
            "staged"=>Self::Staged,"backup-ready"=>Self::BackupReady,"applying"=>Self::Applying,
            "installed"=>Self::Installed,"booted"=>Self::Booted,"reverting"=>Self::Reverting,
            "restored"=>Self::Restored,"confirmed"=>Self::Confirmed,_=>return None,
        })
    }
}

#[derive(Clone,Debug,PartialEq,Eq)]
pub struct Record {
    pub seq:u64,
    pub id:TxnId,
    pub version_new:String,
    pub version_old:String,
    pub new_kernel:Contenido,
    pub old_kernel:Contenido,
    pub phase:Phase,
}

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum Error { Size, Empty, Corrupt, Identity, Sequence, Version, Kernel, Transition, Decision }

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum ShimAction { PrepareBackup, InstallNew, RecoverInterruptedInstall, KeepNew, RequestRollback, RestoreOld, KeepOld, MarkConfirmed }

fn valid_hash(s:&str)->bool {
    s.len()==64 && crate::hash::decode_hex_sha256(s).is_some()
        && crate::hex_of(crate::hash::decode_hex_sha256(s).unwrap())==s
}
fn valid_kernel(k:&Contenido)->bool {
    k.size>0 && k.size<=MAX_IMAGE_SIZE && valid_hash(&k.hash)
}
fn same_identity(a:&Record,b:&Record)->bool {
    a.id==b.id && a.version_new==b.version_new && a.version_old==b.version_old
        && a.new_kernel==b.new_kernel && a.old_kernel==b.old_kernel
}
fn valid_version(s:&str)->bool {
    !s.is_empty() && s.len()<=64 && !s.bytes().any(|b|b==b'\n'||b==b'\r')
        && crate::semver::parse_floor(s).is_some()
}

impl Record {
    pub fn new(id:TxnId,version_new:&str,version_old:&str,
        new_kernel:Contenido,old_kernel:Contenido)->Result<Self,Error> {
        let value=Self{seq:1,id,version_new:version_new.into(),version_old:version_old.into(),
            new_kernel,old_kernel,phase:Phase::Staged};
        value.validate()?;
        Ok(value)
    }
    pub fn validate(&self)->Result<(),Error> {
        if self.seq==0 || self.seq==u64::MAX {return Err(Error::Sequence);}
        if !valid_version(&self.version_new)||!valid_version(&self.version_old) {
            return Err(Error::Version);
        }
        if !valid_kernel(&self.new_kernel)||!valid_kernel(&self.old_kernel) {
            return Err(Error::Kernel);
        }
        Ok(())
    }
    fn body(&self)->String {
        format!("id={}\nversion_new={}\nversion_old={}\nnew_size={}\nnew_hash={}\nold_size={}\nold_hash={}\nphase={}\n",
            self.id.to_hex(),self.version_new,self.version_old,self.new_kernel.size,
            self.new_kernel.hash,self.old_kernel.size,self.old_kernel.hash,self.phase.as_str())
    }
    pub fn format_slot(&self)->Result<Vec<u8>,Error> {
        self.validate()?;
        record::frame_slot(MAGIC,FORMAT,self.seq,&self.body(),SLOT_SIZE).map_err(|_|Error::Corrupt)
    }
    pub fn format_empty()->Vec<u8> {vec![b'\n';IMAGE_SIZE]}
    fn parse_slot(raw:&[u8])->Result<Self,Error> {
        let framed=record::parse(MAGIC,FORMAT,record::committed(raw)).map_err(|e|if matches!(e,RecordError::Vacia) {Error::Empty}else{Error::Corrupt})?;
        if framed.formato!=FORMAT {return Err(Error::Corrupt);}
        let id=TxnId::from_hex(framed.requerido("id").map_err(|_|Error::Corrupt)?).ok_or(Error::Identity)?;
        let value=Self{
            seq:framed.seq,id,
            version_new:framed.requerido("version_new").map_err(|_|Error::Corrupt)?.into(),
            version_old:framed.requerido("version_old").map_err(|_|Error::Corrupt)?.into(),
            new_kernel:Contenido{
                size:framed.requerido("new_size").map_err(|_|Error::Corrupt)?.parse().map_err(|_|Error::Kernel)?,
                hash:framed.requerido("new_hash").map_err(|_|Error::Corrupt)?.into(),
            },
            old_kernel:Contenido{
                size:framed.requerido("old_size").map_err(|_|Error::Corrupt)?.parse().map_err(|_|Error::Kernel)?,
                hash:framed.requerido("old_hash").map_err(|_|Error::Corrupt)?.into(),
            },
            phase:Phase::parse(framed.requerido("phase").map_err(|_|Error::Corrupt)?).ok_or(Error::Transition)?,
        };
        value.validate()?;
        if value.format_slot()?.as_slice()!=raw {return Err(Error::Corrupt);}
        Ok(value)
    }
    pub fn validate_for(&self,bound:&BoundBootRecord)->Result<(),Error> {
        self.validate()?;
        let r=bound.decision();
        if self.id!=r.id || self.version_new!=r.version_nueva || self.version_old!=r.version_anterior {
            return Err(Error::Identity);
        }
        if !matches!(r.decision,Decision::Armado|Decision::Probando|Decision::Confirmado
            |Decision::Revertir|Decision::Revertido) {return Err(Error::Decision);}
        Ok(())
    }
    fn validate_successor(&self,next:&Record)->Result<(),Error> {
        if self.seq.checked_add(1)!=Some(next.seq) {return Err(Error::Sequence);}
        if !same_identity(self,next) {return Err(Error::Identity);}
        let allowed=matches!((self.phase,next.phase),
            (Phase::Staged,Phase::BackupReady|Phase::Reverting)
            |(Phase::BackupReady,Phase::Applying|Phase::Reverting)
            |(Phase::Applying,Phase::BackupReady|Phase::Installed|Phase::Reverting)
            |(Phase::Installed,Phase::Booted|Phase::Reverting)
            |(Phase::Booted,Phase::Reverting|Phase::Confirmed)
            |(Phase::Reverting,Phase::Restored)
            |(Phase::Confirmed,Phase::Reverting));
        if !allowed {return Err(Error::Transition);}
        next.validate()
    }
    pub fn advance(&self,phase:Phase)->Result<Self,Error> {
        let mut next=self.clone();
        next.seq=self.seq.checked_add(1).filter(|n|*n<u64::MAX).ok_or(Error::Sequence)?;
        next.phase=phase;
        self.validate_successor(&next)?;
        Ok(next)
    }
}

pub fn pick(image:&[u8])->Result<Record,Error> {
    if image.len()!=IMAGE_SIZE {return Err(Error::Size);}
    let mut valid:Vec<(usize,Record)>=Vec::new();
    let mut corrupt=false;
    for (index,raw) in image.chunks_exact(SLOT_SIZE).enumerate() {
        match Record::parse_slot(raw) {
            Ok(r)=>{
                if record::ranura(r.seq,SLOTS)!=index {return Err(Error::Sequence);}
                valid.push((index,r));
            }
            Err(Error::Empty)=>{},
            Err(_)=>corrupt=true,
        }
    }
    if valid.is_empty() {return Err(if corrupt {Error::Corrupt}else{Error::Empty});}
    valid.sort_by_key(|(_,r)|r.seq);
    for pair in valid.windows(2) {
        let a=&pair[0].1;let b=&pair[1].1;
        if !same_identity(a,b) {return Err(Error::Identity);}
        if a.seq==b.seq {return Err(Error::Sequence);}
        if a.seq.checked_add(1)==Some(b.seq) {a.validate_successor(b)?;}
    }
    Ok(valid.pop().unwrap().1)
}

pub struct Publication { offset:usize,image:Vec<u8>,next:Record }
impl Publication {
    pub fn prepare_first(before:&[u8],next:Record)->Result<Self,Error> {
        if before.len()!=IMAGE_SIZE || next.seq!=1 || next.phase!=Phase::Staged
            || before.iter().any(|b|!matches!(*b,0|b'\n'|0xff)) {return Err(Error::Size);}
        let offset=record::ranura(next.seq,SLOTS)*SLOT_SIZE;
        let slot=next.format_slot()?;
        let mut image=before.to_vec();
        image[offset..offset+SLOT_SIZE].copy_from_slice(&slot);
        if pick(&image)?!=next {return Err(Error::Corrupt);}
        Ok(Self{offset,image,next})
    }
    pub fn prepare(before:&[u8],next:Record)->Result<Self,Error> {
        let current=pick(before)?;
        current.validate_successor(&next)?;
        let offset=record::ranura(next.seq,SLOTS)*SLOT_SIZE;
        let slot=next.format_slot()?;
        let mut image=before.to_vec();
        image[offset..offset+SLOT_SIZE].copy_from_slice(&slot);
        if pick(&image)?!=next {return Err(Error::Corrupt);}
        Ok(Self{offset,image,next})
    }
    pub fn offset(&self)->usize {self.offset}
    pub fn slot(&self)->&[u8] {&self.image[self.offset..self.offset+SLOT_SIZE]}
    pub fn next(&self)->&Record {&self.next}
    pub fn verify(&self,after:&[u8])->Result<(),Error> {
        if after!=self.image.as_slice() || pick(after)?!=self.next {return Err(Error::Corrupt);}
        Ok(())
    }
}

/// Restricted staging backend. Offsets refer only to the independently
/// certified fixed-size SOSONXT.BIN and SOSONXT.MET files. The caller
/// holds both leases, the installed-kernel lease and the EFI decision
/// lease. write_pair_slot must use the backend's ordered durable slot
/// writer, not a FAT directory update or arbitrary file replacement.
pub trait StageIo {
    fn read_pair(&mut self)->Result<Vec<u8>,()>;
    fn read_stage(&mut self,offset:u64,out:&mut [u8])->Result<(),()>;
    fn write_stage(&mut self,offset:u64,bytes:&[u8])->Result<(),()>;
    fn write_pair_slot(&mut self,index:usize,bytes:&[u8;SLOT_SIZE])->Result<(),()>;
    fn flush(&mut self)->Result<(),()>;
    fn fence_uncertain(&mut self);
}

/// The prepared candidate is immutable across retries. A blank image
/// (or an interrupted first slot consisting only of blank/expected
/// bytes in the correct location) is recoverable. Never erase a foreign
/// valid record, another slot, or unrelated corrupt bytes.
fn initial_publication(before:&[u8],next:&Record)->Result<Publication,Error>{
    if before.len()!=IMAGE_SIZE || next.seq!=1 || next.phase!=Phase::Staged{
        return Err(Error::Size);
    }
    let blank=|b:u8|matches!(b,0|b'\n'|0xff);
    let at=record::ranura(next.seq,SLOTS)*SLOT_SIZE;
    let want=next.format_slot()?;
    for (i,&byte) in before.iter().enumerate(){
        if !blank(byte) && (!(at..at+SLOT_SIZE).contains(&i) || byte!=want[i-at]){
            return Err(Error::Corrupt);
        }
    }
    // A valid but different record is never an interrupted first write.
    if let Ok(selected)=pick(before){
        if selected!=*next{return Err(Error::Identity);}
    }
    let mut image=before.to_vec();
    image[at..at+SLOT_SIZE].copy_from_slice(&want);
    if pick(&image)?!=*next{return Err(Error::Corrupt);}
    Ok(Publication{offset:at,image,next:next.clone()})
}

/// Stream an admitted kernel into its fixed slot. Source is a stable,
/// independently authenticated release artifact (exact length supplied
/// by the caller). Hash it before mutation and again during copying.
/// Only write aligned pages covering the artifact; canonicalize the
/// final page padding. The unused tail is not part of this artifact.
/// Do not publish a pair until flush and complete readback succeed.
///
/// No EFI decision is published here. The privileged inventory
/// coordinator must check the closed predecessor, Prepared root and
/// independently measured installed kernel before entering this API.
pub fn stage_first(next:&Record,io:&mut impl StageIo,
    source:impl FnMut(u64,&mut [u8])->Result<(),()>)->Result<(),Error>{
    stage(next,None,io,source)
}

/// Stage over the finished pair of the previous transaction. `closed` is
/// the selected EFI decision, and the caller must have authenticated that
/// its transaction is terminal: from here on its pair is unrecoverable.
pub fn stage_successor(next:&Record,closed:&BoundBootRecord,io:&mut impl StageIo,
    source:impl FnMut(u64,&mut [u8])->Result<(),()>)->Result<(),Error>{
    stage(next,Some(closed),io,source)
}

/// Slots to erase, in order, so that the pair of a closed transaction can
/// be replaced. The newest record goes last: after any cut the image still
/// selects the terminal phase, or nothing. Any other order could select an
/// older phase, and under Confirmado a surviving Reverting slot would ask
/// the shim for a rollback. An unreadable slot is a torn write; no boot
/// reads the pair for recovery under a closed decision (`superseded`).
fn retirement_order(before:&[u8],next:&Record,closed:&BoundBootRecord)->Result<Vec<usize>,Error>{
    let decision=closed.decision();
    let terminal=match decision.decision{
        Decision::Confirmado=>Phase::Confirmed,
        Decision::Revertido=>Phase::Restored,
        _=>return Err(Error::Decision),
    };
    if decision.id==next.id{return Err(Error::Identity);}
    match pick(before){
        Ok(r)=>{
            r.validate_for(closed)?;
            if r.phase!=terminal{return Err(Error::Transition);}
        },
        Err(Error::Corrupt|Error::Empty)=>{},
        Err(e)=>return Err(e),
    }
    let mut slots:Vec<(u64,usize)>=Vec::new();
    for (index,raw) in before.chunks_exact(SLOT_SIZE).enumerate(){
        match Record::parse_slot(raw){
            Ok(r)=>slots.push((r.seq,index)),
            _ if raw.iter().all(|&b|b==b'\n')=>{},
            _=>slots.push((0,index)),
        }
    }
    slots.sort_unstable();
    Ok(slots.into_iter().map(|(_,index)|index).collect())
}

fn stage(next:&Record,closed:Option<&BoundBootRecord>,io:&mut impl StageIo,
    mut source:impl FnMut(u64,&mut [u8])->Result<(),()>)->Result<(),Error>{
    use super::journal::Medidor;
    const PAGE:usize=4096;
    let result=(||{
        next.validate()?;
        let mut before=io.read_pair().map_err(|_|Error::Corrupt)?;
        // A blank image, this candidate or its own torn first slot need
        // no retirement.
        let (publication,retire)=match (initial_publication(&before,next),closed){
            (Ok(p),_)=>(p,Vec::new()),
            (Err(_),Some(closed))=>{
                let order=retirement_order(&before,next,closed)?;
                (initial_publication(&Record::format_empty(),next)?,order)
            },
            (Err(e),None)=>return Err(e),
        };
        let selected=pick(&before).is_ok_and(|r|r==*next);
        let size=next.new_kernel.size;
        let mut page=[0;PAGE];let mut actual=[0;PAGE];
        let mut offset=0;let mut meter=Medidor::default();
        while offset<size{
            let n=(size-offset).min(PAGE as u64) as usize;
            source(offset,&mut page[..n]).map_err(|_|Error::Kernel)?;
            meter.tramo(&page[..n]);offset+=n as u64;
        }
        if meter.fin()!=next.new_kernel{return Err(Error::Kernel);}
        // Only after the new source is known to be good, and before its
        // bytes replace the ones the retired pair names.
        if !retire.is_empty(){
            for index in retire{
                io.write_pair_slot(index,&[b'\n';SLOT_SIZE]).map_err(|_|Error::Corrupt)?;
                io.flush().map_err(|_|Error::Corrupt)?;
            }
            before=io.read_pair().map_err(|_|Error::Corrupt)?;
            if before!=Record::format_empty(){return Err(Error::Corrupt);}
        }
        // An already selected pair is read-only. Even a damaged staged
        // image must not be silently repaired behind that selection.
        offset=0;let mut meter=Medidor::default();
        while offset<size{
            let n=(size-offset).min(PAGE as u64) as usize;
            page.fill(0);
            source(offset,&mut page[..n]).map_err(|_|Error::Kernel)?;
            meter.tramo(&page[..n]);
            io.read_stage(offset,&mut actual).map_err(|_|Error::Kernel)?;
            if actual!=page{
                if selected{return Err(Error::Kernel);}
                io.write_stage(offset,&page).map_err(|_|Error::Kernel)?;
            }
            offset+=n as u64;
        }
        if meter.fin()!=next.new_kernel{return Err(Error::Kernel);}
        if !selected{io.flush().map_err(|_|Error::Kernel)?;}
        offset=0;let mut meter=Medidor::default();
        while offset<size{
            let n=(size-offset).min(PAGE as u64) as usize;
            io.read_stage(offset,&mut actual).map_err(|_|Error::Kernel)?;
            if actual[n..].iter().any(|&b|b!=0){return Err(Error::Kernel);}
            meter.tramo(&actual[..n]);offset+=n as u64;
        }
        if meter.fin()!=next.new_kernel ||
            io.read_pair().map_err(|_|Error::Corrupt)?!=before{return Err(Error::Corrupt);}
        if selected{return publication.verify(&before);}
        let slot=publication.slot().try_into().map_err(|_|Error::Size)?;
        io.write_pair_slot(publication.offset()/SLOT_SIZE,slot).map_err(|_|Error::Corrupt)?;
        io.flush().map_err(|_|Error::Corrupt)?;
        publication.verify(&io.read_pair().map_err(|_|Error::Corrupt)?)
    })();
    if result.is_err(){io.fence_uncertain();}
    result
}

/// With a closed decision, a pair that is not its own (another operation's,
/// blank or torn) is only the staging of a successor that was never armed: the
/// installed kernel stays, and the kernel itself checks it against the journal.
/// Never true while a decision is pending: there the pair must match.
pub fn superseded(bound:&BoundBootRecord,pair:&Result<Record,Error>)->bool {
    matches!(bound.decision().decision,Decision::Confirmado|Decision::Revertido)
        && !matches!(pair,Ok(p) if p.id==bound.decision().id)
}

pub fn shim_action(decision:Decision,phase:Phase)->Result<ShimAction,Error> {
    use Decision as D;use Phase as P;use ShimAction as A;
    Ok(match (decision,phase) {
        (D::Armado,P::Staged)=>A::PrepareBackup,
        (D::Armado,P::BackupReady)=>A::InstallNew,
        (D::Armado,P::Applying)=>A::RecoverInterruptedInstall,
        (D::Armado,P::Installed)=>A::RequestRollback,
        (D::Armado,P::Booted)=>A::KeepNew,
        (D::Armado,P::Reverting|P::Restored)=>A::RequestRollback,
        (D::Probando,P::Booted)=>A::KeepNew,
        (D::Probando,P::Reverting)=>A::RequestRollback,
        (D::Confirmado,P::Booted)=>A::MarkConfirmed,
        (D::Confirmado,P::Confirmed)=>A::KeepNew,
        (D::Confirmado,P::Reverting)=>A::RequestRollback,
        (D::Revertir,P::Staged|P::BackupReady|P::Applying|P::Installed|P::Booted|P::Reverting|P::Confirmed)=>A::RestoreOld,
        (D::Revertir,P::Restored)=>A::KeepOld,
        (D::Revertido,P::Restored)=>A::KeepOld,
        _=>return Err(Error::Decision),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    fn fixture()->Record {
        Record::new(TxnId::from_manifest(b"kernel pair fixture"),"1.1.0","1.0.0",
            Contenido{size:3,hash:crate::hex_sha256(b"new")},
            Contenido{size:3,hash:crate::hex_sha256(b"old")}).unwrap()
    }
    #[test]
    fn a_foreign_pair_is_tolerated_only_under_a_closed_decision() {
        use crate::txn::bootrec::BootRecord;
        let own=fixture();
        let mut other=own.clone();other.id=TxnId::from_manifest(b"successor");
        for (decision,closed) in [(Decision::Armado,false),(Decision::Probando,false),
            (Decision::Confirmado,true),(Decision::Revertir,false),(Decision::Revertido,true)] {
            let mut record=BootRecord::nuevo(decision,own.id,"1.1.0","1.0.0",5).con_punto(own.id);
            record.elevar_suelo("1.0.0").unwrap();
            let bound=BoundBootRecord::new(record,[1;32],[2;32]).unwrap();
            assert!(!superseded(&bound,&Ok(own.clone())));
            for pair in [Ok(other.clone()),Err(Error::Empty),Err(Error::Corrupt)] {
                assert_eq!(superseded(&bound,&pair),closed,"{decision:?}");
            }
        }
    }
    struct StageDisk{
        pair:Vec<u8>,stage:Vec<u8>,cut:u8,
        data_writes:usize,pair_writes:usize,fenced:bool,
    }
    impl StageIo for StageDisk{
        fn read_pair(&mut self)->Result<Vec<u8>,()>{Ok(self.pair.clone())}
        fn read_stage(&mut self,offset:u64,out:&mut [u8])->Result<(),()>{
            let at=usize::try_from(offset).map_err(|_|())?;
            out.copy_from_slice(self.stage.get(at..at+out.len()).ok_or(())?);Ok(())
        }
        fn write_stage(&mut self,offset:u64,bytes:&[u8])->Result<(),()>{
            if self.fenced || offset%4096!=0 || bytes.len()!=4096{return Err(());}
            let at=offset as usize;
            self.stage.get_mut(at..at+bytes.len()).ok_or(())?.copy_from_slice(bytes);
            self.data_writes+=1;
            if self.cut==1{Err(())}else{Ok(())}
        }
        fn write_pair_slot(&mut self,index:usize,bytes:&[u8;SLOT_SIZE])->Result<(),()>{
            if self.fenced{return Err(());}
            let at=index*SLOT_SIZE;
            let n=if self.cut==3{512}else{SLOT_SIZE};
            self.pair[at..at+n].copy_from_slice(&bytes[..n]);self.pair_writes+=1;
            if matches!(self.cut,3|4){Err(())}else{Ok(())}
        }
        fn flush(&mut self)->Result<(),()>{if self.cut==2{Err(())}else{Ok(())}}
        fn fence_uncertain(&mut self){self.fenced=true;}
    }
    #[test]
    fn first_kernel_staging_recovers_data_and_pair_cuts_without_overwriting_selected_bytes(){
        let bytes:Vec<u8>=(0..5001).map(|i|(i%251) as u8).collect();
        let mut next=fixture();next.new_kernel=Contenido::de(&bytes);
        let source=|offset:u64,out:&mut [u8]|{
            let at=offset as usize;
            out.copy_from_slice(&bytes[at..at+out.len()]);Ok(())
        };
        for cut in 0..=4{
            let mut disk=StageDisk{pair:Record::format_empty(),stage:vec![0xa5;8192],
                cut,data_writes:0,pair_writes:0,fenced:false};
            let result=stage_first(&next,&mut disk,source);
            if cut!=0{
                assert!(result.is_err());assert!(disk.fenced);
                if cut<=2{assert!(matches!(pick(&disk.pair),Err(Error::Empty)));}
                // New lease over the durable media, not resetting the
                // fenced writer. Interrupted pair publication is exact.
                disk=StageDisk{pair:disk.pair,stage:disk.stage,cut:0,
                    data_writes:disk.data_writes,pair_writes:disk.pair_writes,fenced:false};
                stage_first(&next,&mut disk,source).unwrap();
            }else{result.unwrap();}
            assert_eq!(pick(&disk.pair).unwrap(),next);
            assert_eq!(&disk.stage[..bytes.len()],bytes.as_slice());
            assert!(disk.stage[bytes.len()..].iter().all(|&b|b==0));
            let counts=(disk.data_writes,disk.pair_writes);
            stage_first(&next,&mut disk,source).unwrap();
            assert_eq!((disk.data_writes,disk.pair_writes),counts);
            disk.stage[0]^=1;
            assert!(stage_first(&next,&mut disk,source).is_err());
            assert_eq!((disk.data_writes,disk.pair_writes),counts);
        }
        let mut disk=StageDisk{pair:Record::format_empty(),stage:vec![0;8192],
            cut:0,data_writes:0,pair_writes:0,fenced:false};
        let wrong=|_:u64,out:&mut [u8]|{out.fill(0);Ok(())};
        assert!(stage_first(&next,&mut disk,wrong).is_err());
        assert_eq!((disk.data_writes,disk.pair_writes),(0,0));
        let foreign=Publication::prepare_first(&Record::format_empty(),fixture()).unwrap();
        let mut disk=StageDisk{pair:foreign.image,stage:vec![0;8192],
            cut:0,data_writes:0,pair_writes:0,fenced:false};
        assert!(stage_first(&next,&mut disk,source).is_err());
        assert_eq!((disk.data_writes,disk.pair_writes),(0,0));
    }

    #[test]
    fn four_slot_pair_metadata_survives_torn_latest_publication() {
        let empty=Record::format_empty();
        let first=fixture();
        let p=Publication::prepare_first(&empty,first.clone()).unwrap();
        let image=p.image.clone();
        let backup=first.advance(Phase::BackupReady).unwrap();
        let p=Publication::prepare(&image,backup.clone()).unwrap();
        let mut torn=p.image.clone();
        torn[p.offset]=b'X';
        assert_eq!(pick(&torn).unwrap(),first);
        assert_eq!(pick(&p.image).unwrap(),backup);
    }
    #[test]
    fn ordered_pair_publication_survives_a_cut_at_any_sector() {
        let mut image=Record::format_empty();
        let mut before=None;
        let mut next=fixture();
        for phase in [Phase::BackupReady,Phase::Applying,Phase::Installed,Phase::Booted,
            Phase::Reverting,Phase::Restored] {
            let p=if before.is_none() {Publication::prepare_first(&image,next.clone())}
                else {Publication::prepare(&image,next.clone())}.unwrap();
            crate::record::cut_test::every_cut(&image,p.offset(),p.slot(),|torn,done| {
                let got=pick(torn).ok();
                assert!(got==before && !done || got.as_ref()==Some(&next));
            });
            image=p.image.clone();
            before=Some(next.clone());
            next=next.advance(phase).unwrap();
        }
    }
    #[test]
    fn kernel_pair_phases_are_ordered_and_bound_to_one_transaction() {
        let staged=fixture();
        let backup=staged.advance(Phase::BackupReady).unwrap();
        let applying=backup.advance(Phase::Applying).unwrap();
        let installed=applying.advance(Phase::Installed).unwrap();
        let booted=installed.advance(Phase::Booted).unwrap();
        assert_eq!(booted.phase,Phase::Booted);
        assert_eq!(booted.advance(Phase::Confirmed).unwrap().phase,Phase::Confirmed);
        assert!(booted.advance(Phase::BackupReady).is_err());
        let mut foreign=booted.clone();foreign.id=TxnId::from_manifest(b"other");
        assert!(booted.validate_successor(&foreign).is_err());
    }
    #[test]
    fn shim_decisions_never_boot_a_mixed_kernel_pair() {
        assert_eq!(shim_action(Decision::Armado,Phase::Staged),Ok(ShimAction::PrepareBackup));
        assert_eq!(shim_action(Decision::Armado,Phase::Installed),Ok(ShimAction::RequestRollback));
        assert_eq!(shim_action(Decision::Armado,Phase::Booted),Ok(ShimAction::KeepNew));
        assert_eq!(shim_action(Decision::Revertir,Phase::Booted),Ok(ShimAction::RestoreOld));
        assert_eq!(shim_action(Decision::Revertido,Phase::Restored),Ok(ShimAction::KeepOld));
        assert!(shim_action(Decision::Confirmado,Phase::Restored).is_err());
    }
    fn closed_pair(terminal:Phase)->(BoundBootRecord,Record,Vec<u8>){
        use crate::txn::bootrec::BootRecord;
        let mut pair=fixture();
        let mut image=Record::format_empty();
        let put=|image:&mut Vec<u8>,p:&Publication|
            image[p.offset()..p.offset()+SLOT_SIZE].copy_from_slice(p.slot());
        put(&mut image,&Publication::prepare_first(&Record::format_empty(),pair.clone()).unwrap());
        let phases:&[Phase]=if terminal==Phase::Confirmed{
            &[Phase::BackupReady,Phase::Applying,Phase::Installed,Phase::Booted,Phase::Confirmed]
        }else{&[Phase::BackupReady,Phase::Applying,Phase::Installed,Phase::Booted,
            Phase::Reverting,Phase::Restored]};
        for phase in phases{
            pair=pair.advance(*phase).unwrap();
            let p=Publication::prepare(&image,pair.clone()).unwrap();put(&mut image,&p);
        }
        let decision=if terminal==Phase::Confirmed{Decision::Confirmado}else{Decision::Revertido};
        let mut r=BootRecord::nuevo(decision,pair.id,"1.1.0","1.0.0",5).con_punto(pair.id);
        r.elevar_suelo("1.0.0").unwrap();
        (BoundBootRecord::new(r,[1;32],[2;32]).unwrap(),pair,image)
    }
    /// Loses power at the n-th durable write, whole or after one sector.
    struct CutDisk{pair:Vec<u8>,stage:Vec<u8>,left:usize,torn:bool,fenced:bool}
    impl CutDisk{
        fn put(&mut self,pair:bool,at:usize,bytes:&[u8])->Result<(),()>{
            if self.fenced{return Err(());}
            let cut=self.left==0;
            let n=if cut{if self.torn{512}else{0}}else{bytes.len()};
            let target=if pair{&mut self.pair}else{&mut self.stage};
            target[at..at+n].copy_from_slice(&bytes[..n]);
            if cut{return Err(());}
            self.left-=1;Ok(())
        }
    }
    impl StageIo for CutDisk{
        fn read_pair(&mut self)->Result<Vec<u8>,()>{Ok(self.pair.clone())}
        fn read_stage(&mut self,offset:u64,out:&mut [u8])->Result<(),()>{
            let at=offset as usize;out.copy_from_slice(self.stage.get(at..at+out.len()).ok_or(())?);Ok(())
        }
        fn write_stage(&mut self,offset:u64,bytes:&[u8])->Result<(),()>{self.put(false,offset as usize,bytes)}
        fn write_pair_slot(&mut self,index:usize,bytes:&[u8;SLOT_SIZE])->Result<(),()>{
            self.put(true,index*SLOT_SIZE,bytes)
        }
        fn flush(&mut self)->Result<(),()>{if self.fenced{Err(())}else{Ok(())}}
        fn fence_uncertain(&mut self){self.fenced=true;}
    }
    #[test]
    fn every_cut_while_replacing_a_closed_pair_boots_and_recovers(){
        let bytes:Vec<u8>=(0..5001).map(|i|(i%251) as u8).collect();
        let source=|offset:u64,out:&mut [u8]|{
            let at=offset as usize;out.copy_from_slice(&bytes[at..at+out.len()]);Ok(())
        };
        for terminal in [Phase::Confirmed,Phase::Restored]{
            let (closed,old,image)=closed_pair(terminal);
            assert_eq!(pick(&image).unwrap(),old);
            let next=Record::new(TxnId::from_manifest(b"successor"),"1.2.0",closed.decision().version_efectiva(),
                Contenido::de(&bytes),if terminal==Phase::Confirmed{old.new_kernel.clone()}
                    else{old.old_kernel.clone()}).unwrap();
            // Four retired slots, two kernel pages and the first slot.
            for cut in 0..=7{for torn in [false,true]{
                let mut disk=CutDisk{pair:image.clone(),stage:vec![0xa5;8192],left:cut,torn,fenced:false};
                let result=stage_successor(&next,&closed,&mut disk,source);
                assert_eq!(result.is_ok(),cut==7,"{terminal:?} {cut} {torn} {result:?}");
                // The shim keeps the installed kernel after every cut.
                let seen=pick(&disk.pair);
                if !superseded(&closed,&seen){
                    let action=shim_action(closed.decision().decision,seen.unwrap().phase).unwrap();
                    assert!(matches!(action,ShimAction::KeepNew|ShimAction::KeepOld),"{action:?}");
                }
                let mut disk=CutDisk{pair:disk.pair,stage:disk.stage,left:99,torn:false,fenced:false};
                stage_successor(&next,&closed,&mut disk,source).unwrap();
                assert_eq!(pick(&disk.pair).unwrap(),next);
                assert_eq!(&disk.stage[..bytes.len()],bytes.as_slice());
                let left=disk.left;
                stage_successor(&next,&closed,&mut disk,source).unwrap();
                assert_eq!(disk.left,left);
            }}
            let refuse=|next:&Record,closed:&BoundBootRecord,pair:&Vec<u8>,good:bool|{
                let mut disk=CutDisk{pair:pair.clone(),stage:vec![0xa5;8192],left:99,torn:false,fenced:false};
                assert!(stage_successor(next,closed,&mut disk,|offset,out:&mut [u8]|
                    if good{source(offset,out)}else{out.fill(0);Ok(())}).is_err());
                assert!(disk.fenced);assert_eq!(disk.left,99);assert_eq!(&disk.pair,pair);
            };
            // A bad source, an open decision, another closed transaction
            // and a pair which is not finished leave everything in place.
            refuse(&next,&closed,&image,false);
            for decision in [Decision::Armado,Decision::Probando,Decision::Revertir]{
                let mut r=closed.decision().clone();r.decision=decision;
                refuse(&next,&BoundBootRecord::new(r,[1;32],[2;32]).unwrap(),&image,true);
            }
            let mut r=closed.decision().clone();
            r.id=TxnId::from_manifest(b"foreign");r.dir=r.id.dir();r.punto=Some(r.id);
            refuse(&next,&BoundBootRecord::new(r,[1;32],[2;32]).unwrap(),&image,true);
            let mut open=image.clone();
            let at=record::ranura(old.seq,SLOTS)*SLOT_SIZE;
            open[at..at+SLOT_SIZE].fill(b'\n');
            refuse(&next,&closed,&open,true);
            // The plain entry point never replaces a pair.
            let mut disk=CutDisk{pair:image.clone(),stage:vec![0xa5;8192],left:99,torn:false,fenced:false};
            assert!(stage_first(&next,&mut disk,source).is_err());
            assert_eq!(disk.pair,image);
        }
    }
}
