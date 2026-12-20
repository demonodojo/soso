//! One-shot trial launch reservation. Consuming it is NOT accreditation
//! of userspace. A caller must first observe the actual pair, then consume
//! under exclusive durable root ownership, before any trial process runs.
//! No token is reconstructible from an existing receipt after restart.
use alloc::{format,string::String,vec::Vec};
use super::{bootrec::{BootRecord,BootLayout,Decision},journal::Journal,TxnState,history};

pub const ATTEMPT_NAME:&str="trial-attempt.rec";
pub const TEST_REQUEST_NAME:&str="trial-test-request.rec";
pub const MAX_RECEIPT:usize=512;

#[derive(Clone,Debug,PartialEq,Eq)]
pub struct Binding { base:String, receipt:Vec<u8> }
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum Error { Decision, Journal, Identity, Limit, AlreadyConsumed, Foreign, Read, Write, Verify }
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum Status { Available, Consumed }

impl Binding {
    /// Caller independently verifies root, running kernel and retained
    /// backup. The digest binds the complete canonical records, not just
    /// an abbreviated operation directory or release label.
    pub fn new(record:&BootRecord,journal:&Journal,guid:&str)->Result<Self,Error> {
        if record.decision!=Decision::Probando || record.punto!=Some(record.id)
            || record.dir!=record.id.dir() || record.seq.checked_add(2).is_none_or(|n|n==u64::MAX)
            || !record.permite_version(&record.version_anterior)
            || !record.permite_version(&record.version_nueva) {return Err(Error::Decision);}
        if journal.id!=record.id || journal.estado!=TxnState::Probando
            || journal.version_nueva!=record.version_nueva || journal.version_anterior!=record.version_anterior
            || journal.seq.checked_add(1).is_none_or(|n|n==u64::MAX)
            || journal.kernel_anterior.is_none() {
            return Err(Error::Journal);
        }
        journal.validate_native().map_err(|_|Error::Journal)?;
        if guid.is_empty() || guid.len()>64 || !guid.bytes().all(|b|b.is_ascii_hexdigit() || b==b'-') {
            return Err(Error::Identity);
        }
        let j=journal.format();
        if j.len()>history::MAX_RECORD {return Err(Error::Limit);}
        let r=record.format_layout(BootLayout::Native).map_err(|_|Error::Decision)?;
        let receipt=format!("SOSO-OTA-TRIAL-ATTEMPT v1\nesp={guid}\nid={}\nboot_seq={}\njournal_seq={}\nrecord={}\njournal={}\n",
            record.id.to_hex(),record.seq,journal.seq,crate::hex_sha256(&r),crate::hex_sha256(&j)).into_bytes();
        if receipt.len()>MAX_RECEIPT {return Err(Error::Limit);}
        Ok(Self{base:format!("{}/{}",history::BASE,record.dir),receipt})
    }
    pub fn path(&self)->String {format!("{}/{}",self.base,ATTEMPT_NAME)}
    pub fn test_request_path(&self)->String {format!("{}/{}",self.base,TEST_REQUEST_NAME)}
    pub fn receipt(&self)->&[u8] {&self.receipt}
    pub fn inspect(&self,existing:Option<&[u8]>)->Result<Status,Error> {
        match existing {
            None=>Ok(Status::Available),
            Some(bytes) if bytes==self.receipt.as_slice()=>Ok(Status::Consumed),
            Some(_)=>Err(Error::Foreign),
        }
    }
}

/// Format-4 trial binding. Unlike the legacy binding, this receipt includes
/// both publisher and installation metadata digests and hashes the complete
/// canonical A2 decision record.
#[derive(Clone,Debug,PartialEq,Eq)]
pub struct BoundBinding {
    base:String,
    receipt:Vec<u8>,
    id:super::TxnId,
    boot_seq:u64,
    transaction_digest:crate::Hash256,
}
impl BoundBinding {
    pub fn new(record:&super::bootrec::BoundBootRecord,journal:&Journal,guid:&str,
        transaction_raw:&[u8])->Result<Self,Error> {
        let r=record.decision();
        if r.decision!=Decision::Probando || r.punto!=Some(r.id) || r.dir!=r.id.dir()
            || r.seq.checked_add(2).is_none_or(|n|n==u64::MAX)
            || !r.permite_version(&r.version_anterior) || !r.permite_version(&r.version_nueva) {
            return Err(Error::Decision);
        }
        if journal.id!=r.id || journal.estado!=TxnState::Probando
            || journal.version_nueva!=r.version_nueva || journal.version_anterior!=r.version_anterior
            || journal.kernel_anterior.is_none() {
            return Err(Error::Journal);
        }
        journal.validate_native().map_err(|_|Error::Journal)?;
        record.verify_inventory(journal,transaction_raw).map_err(|_|Error::Identity)?;
        if guid.is_empty() || guid.len()>64 || !guid.bytes().all(|b|b.is_ascii_hexdigit()||b==b'-') {
            return Err(Error::Identity);
        }
        let j=journal.format();
        if j.len()>history::MAX_RECORD {return Err(Error::Limit);}
        let raw=record.format().map_err(|_|Error::Decision)?;
        let receipt=format!("SOSO-OTA-A2-TRIAL-ATTEMPT v1\nesp={guid}\nid={}\nboot_seq={}\njournal_seq={}\nrelease_metadata={}\ntransaction_metadata={}\nrecord={}\njournal={}\n",
            r.id.to_hex(),r.seq,journal.seq,crate::hex_of(record.release_metadata_digest()),
            crate::hex_of(record.transaction_metadata_digest()),crate::hex_sha256(&raw),crate::hex_sha256(&j)).into_bytes();
        if receipt.len()>MAX_RECEIPT {return Err(Error::Limit);}
        Ok(Self{base:format!("{}/{}",history::BASE,r.dir),receipt,id:r.id,
            boot_seq:r.seq,transaction_digest:record.transaction_metadata_digest()})
    }
    pub fn path(&self)->String {format!("{}/{}",self.base,ATTEMPT_NAME)}
    pub fn receipt(&self)->&[u8] {&self.receipt}
    pub fn digest(&self)->crate::Hash256 {crate::sha256(&self.receipt)}
    pub fn id(&self)->super::TxnId {self.id}
    pub fn boot_seq(&self)->u64 {self.boot_seq}
    pub fn transaction_digest(&self)->crate::Hash256 {self.transaction_digest}
    pub fn inspect(&self,existing:Option<&[u8]>)->Result<Status,Error> {
        match existing {
            None=>Ok(Status::Available),
            Some(bytes) if bytes==self.receipt.as_slice()=>Ok(Status::Consumed),
            Some(_)=>Err(Error::Foreign),
        }
    }
}

#[must_use]
pub struct BoundLaunchPermit { binding:BoundBinding }
impl BoundLaunchPermit {
    pub fn binding(&self)->&BoundBinding {&self.binding}
}

/// Caller holds exclusive root ownership; create must be a durable CoW
/// create-if-absent, never replacement. Even malformed/empty prior
/// receipts block reuse. Failure after submitting a write fences storage.
pub trait Store {
    fn read(&mut self,path:&str,max:usize)->Result<Option<Vec<u8>>,()>;
    fn create_once(&mut self,path:&str,bytes:&[u8])->Result<(),()>;
    fn fence_uncertain(&mut self);
}
/// Volatile authority for this boot only. Not Clone, no deserializer,
/// no constructor from a previously consumed receipt. A future trusted
/// launch path must consume this value, rather than infer launch from disk.
#[must_use]
pub struct LaunchPermit { binding:Binding }
impl LaunchPermit {
    pub fn binding(&self)->&Binding {&self.binding}

    /// Future trusted launch coordinator only, AFTER observing success
    /// of the exact trial process and re-certifying the active pair.
    /// The caller's health accreditation is outside this module; having
    /// a receipt or a permit alone is NOT evidence of that success.
    /// Consume the volatile permit and prepare one checked journal step.
    /// No persistence, EFI write or launch is performed here.
    pub fn prepare_confirmation_after_health(self, record:&BootRecord,
        copies:[Option<&[u8]>;2],guid:&str,durable_receipt:&[u8])
        ->Result<ConfirmationStep,Error>
    {
        let mut j=Journal::pick_native(copies).map_err(|_|Error::Journal)?;
        let current=Binding::new(record,&j,guid)?;
        if current!=self.binding || current.inspect(Some(durable_receipt))?!=Status::Consumed {
            return Err(Error::Foreign);
        }
        j.avanzar(super::TxnEvent::PruebaSuperada).map_err(|_|Error::Journal)?;
        let bytes=j.prepare_native_advance(copies).map_err(|_|Error::Journal)?;
        if bytes.len()>history::MAX_RECORD {return Err(Error::Limit);}
        Ok(ConfirmationStep{index:(j.seq%2) as usize,journal:j,bytes})
    }
}

/// Caller must durably write and verify this alternating journal copy,
/// preserve its neighbor, and reconcile EFI separately after restart.
pub struct ConfirmationStep {
    pub index:usize,
    pub journal:Journal,
    pub bytes:Vec<u8>,
}

pub fn consume_bound(store:&mut impl Store,binding:BoundBinding)->Result<BoundLaunchPermit,Error> {
    let path=binding.path();
    let before=store.read(&path,MAX_RECEIPT).map_err(|_|Error::Read)?;
    if binding.inspect(before.as_deref())?!=Status::Available {return Err(Error::AlreadyConsumed);}
    if store.create_once(&path,binding.receipt()).is_err() {
        store.fence_uncertain();
        return Err(Error::Write);
    }
    match store.read(&path,MAX_RECEIPT) {
        Ok(Some(bytes)) if bytes==binding.receipt()=>Ok(BoundLaunchPermit{binding}),
        _=>{store.fence_uncertain();Err(Error::Verify)}
    }
}

pub fn consume(store:&mut impl Store,binding:Binding)->Result<LaunchPermit,Error> {
    let path=binding.path();
    let before=store.read(&path,MAX_RECEIPT).map_err(|_|Error::Read)?;
    if binding.inspect(before.as_deref())?!=Status::Available {return Err(Error::AlreadyConsumed);}
    if store.create_once(&path,binding.receipt()).is_err() {
        store.fence_uncertain();
        return Err(Error::Write);
    }
    match store.read(&path,MAX_RECEIPT) {
        Ok(Some(bytes)) if bytes==binding.receipt()=>Ok(LaunchPermit{binding}),
        _=>{store.fence_uncertain();Err(Error::Verify)}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::txn::{TxnId,journal::Contenido};
    fn fixture()->(BootRecord,Journal) {
        let id=TxnId::from_manifest(b"trial launch");
        let r=BootRecord::nuevo(Decision::Probando,id,"1.1.0","1.0.0",7).con_punto(id);
        let mut j=Journal::nuevo(id,"1.1.0","1.0.0");
        j.estado=TxnState::Probando;j.seq=9;
        let k=Contenido{size:3,hash:crate::hex_sha256(b"elf")};
        j.kernel_nuevo=Some(k.clone());j.kernel_anterior=Some(k);
        (r,j)
    }
    #[derive(Default)]
    struct Mem{bytes:Option<Vec<u8>>,writes:usize,fail:u8,fenced:bool}
    impl Store for Mem {
        fn read(&mut self,_:&str,_:usize)->Result<Option<Vec<u8>>,()> {
            if self.fail==2 && self.writes!=0 {Err(())} else {Ok(self.bytes.clone())}
        }
        fn create_once(&mut self,_:&str,b:&[u8])->Result<(),()> {
            if self.bytes.is_some() || self.fenced {return Err(());}
            self.writes+=1;
            self.bytes=Some(b.to_vec());
            if self.fail==1 {Err(())} else {Ok(())}
        }
        fn fence_uncertain(&mut self){self.fenced=true;}
    }
    #[test]
    fn bound_trial_receipt_is_one_shot_and_binds_both_metadata_digests() {
        use alloc::collections::BTreeMap;
        use super::super::{bootrec::BoundBootRecord,metadata::{NativeMetadata,FileMetadata},
            journal::{Accion,Entrada,Progreso}};
        let id=TxnId::from_manifest(b"bound trial");
        let mut j=Journal::nuevo(id,"1.1.0","1.0.0");
        j.estado=TxnState::Probando;j.seq=9;
        let old=Contenido{size:3,hash:crate::hex_sha256(b"old")};
        let new=Contenido{size:3,hash:crate::hex_sha256(b"new")};
        j.kernel_anterior=Some(old.clone());j.kernel_nuevo=Some(new.clone());
        j.entradas.push(Entrada{accion:Accion::Reemplazar,progreso:Progreso::Aplicado,
            path:"bin/app".into(),respaldo:Some(old),nuevo:Some(new)});
        let before=FileMetadata{uid:0,gid:0,mode:0o644,mtime:1};
        let after=FileMetadata{uid:0,gid:0,mode:0o755,mtime:2};
        let meta=NativeMetadata::new(&j,BTreeMap::from([("bin/app".into(),before)]),
            BTreeMap::from([("bin/app".into(),after)])).unwrap();
        let transaction=meta.format(&j).unwrap();
        let mut r=BootRecord::nuevo(Decision::Probando,id,"1.1.0","1.0.0",7).con_punto(id);
        r.elevar_suelo("1.0.0").unwrap();
        let bound=BoundBootRecord::new(r.clone(),[3;32],crate::sha256(&transaction)).unwrap();
        let binding=BoundBinding::new(&bound,&j,"abcd",&transaction).unwrap();
        let mut store=Mem::default();
        let permit=consume_bound(&mut store,binding.clone()).unwrap();
        assert_eq!(permit.binding(),&binding);
        drop(permit);
        let mut reboot=Mem{bytes:store.bytes,..Default::default()};
        assert!(matches!(consume_bound(&mut reboot,binding.clone()),Err(Error::AlreadyConsumed)));
        assert_eq!(reboot.writes,0);
        let mut changed=r.clone();changed.seq+=1;
        let changed=BoundBootRecord::new(changed,[3;32],crate::sha256(&transaction)).unwrap();
        assert_eq!(BoundBinding::new(&changed,&j,"abcd",&transaction).unwrap()
            .inspect(Some(binding.receipt())),Err(Error::Foreign));
        let changed=BoundBootRecord::new(r,[4;32],crate::sha256(&transaction)).unwrap();
        assert_eq!(BoundBinding::new(&changed,&j,"abcd",&transaction).unwrap()
            .inspect(Some(binding.receipt())),Err(Error::Foreign));
    }

    #[test]
    fn only_one_launch_per_durable_attempt_even_after_restart() {
        let (r,j)=fixture();
        let b=Binding::new(&r,&j,"abcd").unwrap();
        let mut m=Mem::default();
        let permit=consume(&mut m,b.clone()).unwrap();
        assert_eq!(permit.binding(),&b);
        drop(permit);
        let mut reboot=Mem{bytes:m.bytes,..Default::default()};
        assert!(matches!(consume(&mut reboot,b),Err(Error::AlreadyConsumed)));
        assert_eq!(reboot.writes,0);
    }
    #[test]
    fn receipt_binds_full_records_and_foreign_receipts_fail_closed() {
        let (mut r,mut j)=fixture();
        let b=Binding::new(&r,&j,"abcd").unwrap();
        let raw=b.receipt();
        r.seq+=1;
        assert_eq!(Binding::new(&r,&j,"abcd").unwrap().inspect(Some(raw)),Err(Error::Foreign));
        r.seq-=1;j.seq+=2;
        assert_eq!(Binding::new(&r,&j,"abcd").unwrap().inspect(Some(raw)),Err(Error::Foreign));
        j.seq-=2;
        assert_eq!(Binding::new(&r,&j,"ef01").unwrap().inspect(Some(raw)),Err(Error::Foreign));
        assert_eq!(b.inspect(Some(b"")),Err(Error::Foreign));
        j.estado=TxnState::Confirmado;
        assert!(Binding::new(&r,&j,"abcd").is_err());
    }
    #[test]
    fn confirmation_step_is_bound_to_consumed_live_permit_and_exact_records() {
        let (r,j)=fixture();
        let b=Binding::new(&r,&j,"abcd").unwrap();
        let raw=j.format();
        let mut m=Mem::default();
        let permit=consume(&mut m,b.clone()).unwrap();
        let mut stale=r.clone();stale.seq+=1;
        assert!(matches!(permit.prepare_confirmation_after_health(&stale,[None,Some(&raw)],"abcd",b.receipt()),
            Err(Error::Foreign)));
        let mut m=Mem::default();
        let permit=consume(&mut m,b.clone()).unwrap();
        let step=permit.prepare_confirmation_after_health(&r,[None,Some(&raw)],"abcd",b.receipt()).unwrap();
        assert_eq!(step.index,0);
        assert_eq!(step.journal.estado,TxnState::Confirmado);
        assert_eq!(step.journal.seq,j.seq+1);
        assert_eq!(Journal::pick_native([Some(&step.bytes),Some(&raw)]).unwrap(),step.journal);
        // Durable receipt alone is not a new volatile permit.
        assert!(matches!(consume(&mut m,b),Err(Error::AlreadyConsumed)));
    }

    #[test]
    fn lost_write_ack_or_readback_never_issues_second_permit() {
        let (r,j)=fixture();
        let b=Binding::new(&r,&j,"abcd").unwrap();
        for fail in [1,2] {
            let mut m=Mem{fail,..Default::default()};
            assert!(consume(&mut m,b.clone()).is_err());
            assert!(m.fenced);
            let mut reboot=Mem{bytes:m.bytes,..Default::default()};
            assert!(matches!(consume(&mut reboot,b.clone()),Err(Error::AlreadyConsumed)));
            assert_eq!(reboot.writes,0);
        }
    }
}
