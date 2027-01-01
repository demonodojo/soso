//! V12 backup metadata, separate from the legacy content-only journal.
//! The record is bound to the full transaction identity and exact backup
//! inventory. CRC protects against torn writes, not malicious modification.
use alloc::{collections::BTreeMap, string::String, vec::Vec, format};
use super::{TxnId, journal::{Entrada, ruta_valida}};
use crate::record;

const MAGIC:&str="SOSOTXN metadata";
const FORMAT:u16=1;

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct FileMetadata {
    pub uid:u32,
    pub gid:u32,
    pub mode:u16,
    pub mtime:u64,
}

#[derive(Clone,Debug,PartialEq,Eq)]
pub struct BackupMetadata {
    pub id:TxnId,
    pub files:BTreeMap<String,FileMetadata>,
}

#[derive(Clone,Debug,PartialEq,Eq)]
pub enum MetadataError { Record(record::RecordError), Invalid, Duplicate, Inventory }

fn valid_path(path:&str)->bool {
    ruta_valida(path) && path.trim()==path &&
        !path.chars().any(|c|c.is_control()) &&
        !path.split('/').any(|p|p==".")
}

fn valid_mode(mode:u16)->bool {mode & !0o7777 == 0}

impl BackupMetadata {
    pub fn format(&self)->Result<Vec<u8>,MetadataError> {
        let mut body=format!("id={}\n",self.id.to_hex());
        for (path,m) in &self.files {
            if !valid_path(path)||!valid_mode(m.mode){return Err(MetadataError::Invalid);}
            body.push_str(&format!("m {} {} {:o} {} {}\n",m.uid,m.gid,m.mode,m.mtime,path));
        }
        Ok(record::frame(MAGIC,FORMAT,1,&body))
    }
    pub fn parse(raw:&[u8])->Result<Self,MetadataError> {
        let f=record::parse(MAGIC,FORMAT,raw).map_err(MetadataError::Record)?;
        if f.seq!=1{return Err(MetadataError::Invalid);}
        let mut id=None;
        let mut files=BTreeMap::new();
        for line in f.body.lines() {
            if let Some(value)=line.strip_prefix("id=") {
                if id.is_some(){return Err(MetadataError::Duplicate);}
                id=Some(TxnId::from_hex(value).ok_or(MetadataError::Invalid)?);
                continue;
            }
            let mut fields=line.splitn(6,' ');
            if fields.next()!=Some("m"){return Err(MetadataError::Invalid);}
            let uid=fields.next().and_then(|v|v.parse().ok()).ok_or(MetadataError::Invalid)?;
            let gid=fields.next().and_then(|v|v.parse().ok()).ok_or(MetadataError::Invalid)?;
            let mode=fields.next().and_then(|v|u16::from_str_radix(v,8).ok()).ok_or(MetadataError::Invalid)?;
            let mtime=fields.next().and_then(|v|v.parse().ok()).ok_or(MetadataError::Invalid)?;
            let path=fields.next().ok_or(MetadataError::Invalid)?;
            if !valid_path(path)||!valid_mode(mode){return Err(MetadataError::Invalid);}
            if files.insert(path.into(),FileMetadata{uid,gid,mode,mtime}).is_some(){return Err(MetadataError::Duplicate);}
        }
        Ok(Self{id:id.ok_or(MetadataError::Invalid)?,files})
    }
    /// Require one metadata record per backed-up file, no extras.
    pub fn validate(&self,id:TxnId,entries:&[Entrada])->Result<(),MetadataError> {
        if self.id!=id{return Err(MetadataError::Inventory);}
        let mut expected=alloc::collections::BTreeSet::new();
        for e in entries {
            if !valid_path(&e.path){return Err(MetadataError::Invalid);}
            if e.accion.exige_respaldo() {
                if e.respaldo.is_none() || !expected.insert(e.path.as_str()) ||
                    !self.files.contains_key(&e.path){return Err(MetadataError::Inventory);}
            }
        }
        if expected.len()!=self.files.len(){return Err(MetadataError::Inventory);}
        Ok(())
    }
}

/// Separate versioned native inventory: both sides of each operation are
/// explicit. Do not reinterpret a legacy backup-only record as this format.
/// This record detects mismatched inventories, not adversarial tampering;
/// the caller must independently authenticate the release and own the store.
const NATIVE_MAGIC:&str="SOSOTXN native metadata";
const NATIVE_FORMAT:u16=1;
#[derive(Clone,Debug,PartialEq,Eq)]
pub struct NativeMetadata {
    id:TxnId,
    attempt:u64,
    inventory:String,
    before:BTreeMap<String,FileMetadata>,
    after:BTreeMap<String,FileMetadata>,
}

fn native_path(path:&str)->bool {
    valid_path(path) && super::journal::ruta_nativa(path)
        && (crate::es_administrada(path) || path=="etc/soso-release")
}

fn inventory_hash(j:&super::journal::Journal)->Result<String,MetadataError> {
    j.validate_native().map_err(|_|MetadataError::Inventory)?;
    if j.entradas.is_empty() || j.entradas.len()>super::history::MAX_ENTRADAS {
        return Err(MetadataError::Inventory);
    }
    // Bind immutable identity, action, paths, both content hashes and
    // both kernels. Progress and sequence legitimately change on resume.
    let mut stable=j.clone();
    stable.seq=0;
    stable.estado=super::TxnState::Descargando;
    for e in &mut stable.entradas {
        e.progreso=super::journal::Progreso::Pendiente;
        if !native_path(&e.path) {return Err(MetadataError::Invalid);}
    }
    let bytes=stable.format();
    if bytes.len()>super::history::MAX_RECORD {return Err(MetadataError::Inventory);}
    Ok(crate::hex_sha256(&bytes))
}

impl NativeMetadata {
    pub fn new(j:&super::journal::Journal,before:BTreeMap<String,FileMetadata>,
        after:BTreeMap<String,FileMetadata>)->Result<Self,MetadataError> {
        let m=Self{id:j.id,attempt:0,inventory:inventory_hash(j)?,before,after};
        m.validate(j)?;
        Ok(m)
    }
    pub fn id(&self)->TxnId {self.id}
    pub fn attempt(&self)->u64 {self.attempt}
    /// Declare which attempt the journal's identity belongs to. A wrong
    /// number is caught by `verify_manifest`, never trusted.
    pub fn with_attempt(mut self,attempt:u64)->Self {self.attempt=attempt;self}
    /// The identity must be that of this exact manifest and attempt.
    pub fn verify_manifest(&self,manifest:&[u8])->Result<(),MetadataError> {
        if TxnId::for_attempt(manifest,self.attempt)!=self.id {return Err(MetadataError::Inventory);}
        Ok(())
    }
    pub fn before(&self,path:&str)->Option<&FileMetadata> {self.before.get(path)}
    pub fn after(&self,path:&str)->Option<&FileMetadata> {self.after.get(path)}
    pub fn validate(&self,j:&super::journal::Journal)->Result<(),MetadataError> {
        if self.id!=j.id || self.inventory!=inventory_hash(j)? {
            return Err(MetadataError::Inventory);
        }
        let mut old_count=0usize;
        let mut new_count=0usize;
        for e in &j.entradas {
            let before=self.before(&e.path);
            let after=self.after(&e.path);
            if before.is_some()!=e.respaldo.is_some() || after.is_some()!=e.nuevo.is_some()
                || [before,after].into_iter().flatten().any(|m|
                    m.uid==u32::MAX || m.gid==u32::MAX || m.mode&!0o777!=0) {
                return Err(MetadataError::Inventory);
            }
            old_count+=usize::from(before.is_some());
            new_count+=usize::from(after.is_some());
            // The release identity is never a create/delete operation.
            if e.path=="etc/soso-release" && e.accion!=super::journal::Accion::Reemplazar {
                return Err(MetadataError::Inventory);
            }
        }
        if old_count!=self.before.len() || new_count!=self.after.len() {
            return Err(MetadataError::Inventory);
        }
        Ok(())
    }
    pub fn format(&self,j:&super::journal::Journal)->Result<Vec<u8>,MetadataError> {
        self.validate(j)?;
        // The first attempt keeps the original bytes. A reader without
        // this field rejects a retry instead of misreading it.
        let attempt=if self.attempt==0 {String::new()}else{format!("attempt={}\n",self.attempt)};
        let mut body=format!("id={}\n{attempt}inventory={}\n",self.id.to_hex(),self.inventory);
        for (side,files) in [("old",&self.before),("new",&self.after)] {
            for (path,m) in files {
                body.push_str(&format!("{side} {} {} {:o} {} {}\n",m.uid,m.gid,m.mode,m.mtime,path));
            }
        }
        let raw=record::frame(NATIVE_MAGIC,NATIVE_FORMAT,1,&body);
        if raw.len()>super::history::MAX_RECORD {return Err(MetadataError::Inventory);}
        Ok(raw)
    }
    pub fn parse(raw:&[u8],j:&super::journal::Journal)->Result<Self,MetadataError> {
        if raw.len()>super::history::MAX_RECORD {return Err(MetadataError::Inventory);}
        let f=record::parse(NATIVE_MAGIC,NATIVE_FORMAT,raw).map_err(MetadataError::Record)?;
        if f.formato!=NATIVE_FORMAT || f.seq!=1 {return Err(MetadataError::Invalid);}
        let mut lines=f.body.lines();
        let id=lines.next().and_then(|l|l.strip_prefix("id="))
            .and_then(TxnId::from_hex).ok_or(MetadataError::Invalid)?;
        let mut line=lines.next().ok_or(MetadataError::Invalid)?;
        let mut attempt=0;
        if let Some(value)=line.strip_prefix("attempt=") {
            attempt=value.parse().map_err(|_|MetadataError::Invalid)?;
            line=lines.next().ok_or(MetadataError::Invalid)?;
        }
        let inventory=line.strip_prefix("inventory=").ok_or(MetadataError::Invalid)?.into();
        let mut before=BTreeMap::new();
        let mut after=BTreeMap::new();
        for line in lines {
            let mut fields=line.splitn(6,' ');
            let files=match fields.next() {
                Some("old")=>&mut before, Some("new")=>&mut after,
                _=>return Err(MetadataError::Invalid),
            };
            let uid=fields.next().and_then(|v|v.parse().ok()).ok_or(MetadataError::Invalid)?;
            let gid=fields.next().and_then(|v|v.parse().ok()).ok_or(MetadataError::Invalid)?;
            let mode=fields.next().and_then(|v|u16::from_str_radix(v,8).ok()).ok_or(MetadataError::Invalid)?;
            let mtime=fields.next().and_then(|v|v.parse().ok()).ok_or(MetadataError::Invalid)?;
            let path=fields.next().ok_or(MetadataError::Invalid)?;
            if !native_path(path)||!valid_mode(mode) {return Err(MetadataError::Invalid);}
            if files.insert(path.into(),FileMetadata{uid,gid,mode,mtime}).is_some() {
                return Err(MetadataError::Duplicate);
            }
        }
        let m=Self{id,attempt,inventory,before,after};
        m.validate(j)?;
        // Reject noncanonical forms and unexpected fields, even with valid CRC.
        if m.format(j)?.as_slice()!=raw {return Err(MetadataError::Invalid);}
        Ok(m)
    }
}

/// Publisher-side metadata for the target release. The envelope is
/// independent of installation-specific backups. Both its digest and the
/// manifest digest must come from the trusted release admission path.
#[cfg(feature = "full")]
pub mod release {
    use super::*;
    use crate::{Manifest,hash::Hash256};
    use super::super::journal::{Accion,Journal};

    const MAGIC:&str="SOSOREL native metadata";
    const FORMAT:u16=1;

    #[derive(Clone,Debug,PartialEq,Eq)]
    pub struct ReleaseMetadata {
        manifest:Hash256,
        files:BTreeMap<String,FileMetadata>,
    }

    /// Construct the initial bound decision only after validating both
    /// trusted publisher digests and the exact durable local inventory.
    /// The caller still has to certify backup bytes, current kernel and
    /// storage geometry before publication. This function performs no I/O.
    pub fn bind_armed_decision(decision:super::super::bootrec::BootRecord,j:&Journal,
        manifest_bytes:&[u8],release_raw:&[u8],transaction_raw:&[u8],
        expected_manifest:Hash256,expected_release_metadata:Hash256)
        ->Result<super::super::bootrec::BoundBootRecord,MetadataError> {
        use super::super::{TxnState,bootrec::{Decision,BoundBootRecord}};
        if decision.decision!=Decision::Armado || j.estado!=TxnState::Armado
            || decision.id!=j.id || decision.version_nueva!=j.version_nueva
            || decision.version_anterior!=j.version_anterior {
            return Err(MetadataError::Inventory);
        }
        let release=ReleaseMetadata::admit(release_raw,manifest_bytes,expected_manifest,
            expected_release_metadata)?;
        let metadata=NativeMetadata::parse(transaction_raw,j)?;
        release.validate_transaction(manifest_bytes,j,&metadata)?;
        BoundBootRecord::new(decision,expected_release_metadata,crate::sha256(transaction_raw))
            .map_err(|_|MetadataError::Inventory)
    }

    /// Reconstruct the complete target from an independently admitted
    /// release and measured historical inventory. Reuse the native
    /// planner's preservation rules, then compare the actual live
    /// inventory and every immutable journal change. Checking only
    /// changed entries would miss omissions and unexpected live files.
    /// Both measured maps must come from exclusive authenticated roots;
    /// no caller-supplied digest can substitute for enumeration.
    pub fn verify_confirmed_inventory(bound:&super::super::bootrec::BoundBootRecord,
        journal:&Journal,manifest_bytes:&[u8],release_raw:&[u8],transaction_raw:&[u8],
        before:&BTreeMap<String,super::super::native_plan::FileImage>,
        live:&BTreeMap<String,super::super::native_plan::FileImage>)->Result<(),MetadataError>{
        use super::super::{TxnState,bootrec::Decision,journal::Progreso};
        let decision=bound.decision();
        if decision.decision!=Decision::Confirmado || journal.estado!=TxnState::Confirmado ||
            journal.entradas.iter().any(|e|e.progreso!=Progreso::Aplicado){
            return Err(MetadataError::Inventory);
        }
        let target=authorized_target(bound,journal,manifest_bytes,release_raw,transaction_raw,before)?;
        if &target!=live{return Err(MetadataError::Inventory);}
        Ok(())
    }

    /// The full historical-to-target plan is independent of progress.
    /// Both preparation and confirmation use exactly this reconstruction.
    fn authorized_target(bound:&super::super::bootrec::BoundBootRecord,
        journal:&Journal,manifest_bytes:&[u8],release_raw:&[u8],transaction_raw:&[u8],
        before:&BTreeMap<String,super::super::native_plan::FileImage>)
        ->Result<BTreeMap<String,super::super::native_plan::FileImage>,MetadataError>{
        use super::super::{native_plan,native_plan::FileImage,journal::Contenido};
        let decision=bound.decision();
        journal.validate_native().map_err(|_|MetadataError::Inventory)?;
        let metadata=bound.verify_inventory(journal,transaction_raw)
            .map_err(|_|MetadataError::Inventory)?;
        // Through its attempt, the decision identity pins the manifest.
        metadata.verify_manifest(manifest_bytes)?;
        let release=ReleaseMetadata::admit(release_raw,manifest_bytes,crate::sha256(manifest_bytes),
            bound.release_metadata_digest())?;
        release.validate_transaction(manifest_bytes,journal,&metadata)?;
        let manifest=release.check_manifest(manifest_bytes)?;
        let mut target=BTreeMap::new();
        for entry in &manifest.files{
            if !crate::es_administrada(&entry.path){continue;}
            let m=*release.metadata(&entry.path).ok_or(MetadataError::Inventory)?;
            target.insert(entry.path.clone(),FileImage{
                content:Contenido{size:entry.size,hash:entry.hash_hex.clone()},metadata:m});
        }
        // Native A2 updates include the kernel. Do not silently accept
        // a --sin-kernel identity or a release label without its digest.
        let identity=format!("version={}\nbuild={}\nfecha={}\nkernel={}\n",
            manifest.version_raw,manifest.build,manifest.fecha,manifest.kernel_hash);
        target.insert("etc/soso-release".into(),FileImage{
            content:Contenido::de(identity.as_bytes()),
            metadata:*release.metadata("etc/soso-release").ok_or(MetadataError::Inventory)?});
        if target.len()!=release.len(){return Err(MetadataError::Inventory);}
        native_plan::preserve_empty_files(before,&mut target);
        native_plan::preserve_active_updater(before,&mut target);
        native_plan::preserve_mtime_only(before,&mut target);
        let plan=native_plan::build(journal.id,&journal.version_nueva,&journal.version_anterior,
            journal.kernel_nuevo.clone().ok_or(MetadataError::Inventory)?,
            journal.kernel_anterior.clone().ok_or(MetadataError::Inventory)?,before,&target)
            .map_err(|_|MetadataError::Inventory)?;
        if plan.metadata.with_attempt(metadata.attempt())!=metadata || plan.journal.entradas.len()!=journal.entradas.len(){
            return Err(MetadataError::Inventory);
        }
        for (planned,actual) in plan.journal.entradas.iter().zip(&journal.entradas){
            if planned.path!=actual.path || planned.accion!=actual.accion ||
                planned.nuevo!=actual.nuevo || planned.respaldo!=actual.respaldo{
                return Err(MetadataError::Inventory);
            }
        }
        Ok(target)
    }

    /// Verify the entire live managed inventory at preparation or
    /// application recovery. Only the first outstanding entry may
    /// already have its new image (the file CAS succeeded before the
    /// progress CAS); all later entries must still be historical.
    /// This does not authorize applying, publish EFI or attest health.
    pub fn verify_application_inventory(bound:&super::super::bootrec::BoundBootRecord,
        journal:&Journal,manifest_bytes:&[u8],release_raw:&[u8],transaction_raw:&[u8],
        before:&BTreeMap<String,super::super::native_plan::FileImage>,
        live:&BTreeMap<String,super::super::native_plan::FileImage>)->Result<(),MetadataError>{
        use super::super::{TxnState,bootrec::Decision,journal::Progreso};
        if bound.decision().decision!=Decision::Armado ||
            !matches!(journal.estado,TxnState::Preparado|TxnState::Armado|TxnState::Aplicando|TxnState::Probando){
            return Err(MetadataError::Inventory);
        }
        let target=authorized_target(bound,journal,manifest_bytes,release_raw,transaction_raw,before)?;
        let mut expected=before.clone();
        let mut pending=false;
        for entry in &journal.entradas{
            let first_pending=!pending;
            let use_new=match entry.progreso{
                Progreso::Aplicado if !pending &&
                    matches!(journal.estado,TxnState::Aplicando|TxnState::Probando)=>true,
                Progreso::Respaldado=>{
                    pending=true;
                    journal.estado==TxnState::Aplicando && first_pending &&
                        live.get(&entry.path)==target.get(&entry.path)
                },
                _=>return Err(MetadataError::Inventory),
            };
            if use_new{
                if let Some(image)=target.get(&entry.path){
                    expected.insert(entry.path.clone(),image.clone());
                }else{expected.remove(&entry.path);}
            }
        }
        if &expected!=live{return Err(MetadataError::Inventory);}
        Ok(())
    }

    impl ReleaseMetadata {
        pub fn len(&self)->usize {self.files.len()}
        /// Metadata for one publisher-managed target path.
        pub fn metadata(&self,path:&str)->Option<&FileMetadata> {self.files.get(path)}

        /// Canonical target inventory, in path order.
        pub fn iter(&self)->impl Iterator<Item=(&str,&FileMetadata)> {
            self.files.iter().map(|(path,metadata)|(path.as_str(),metadata))
        }

        pub fn new(manifest_bytes:&[u8],files:BTreeMap<String,FileMetadata>)
            ->Result<Self,MetadataError> {
            let m=Self{manifest:crate::sha256(manifest_bytes),files};
            m.check_manifest(manifest_bytes)?;
            Ok(m)
        }

        fn check_manifest(&self,raw:&[u8])->Result<Manifest,MetadataError> {
            if raw.len()>super::super::history::MAX_RECORD || crate::sha256(raw)!=self.manifest {
                return Err(MetadataError::Inventory);
            }
            let text=core::str::from_utf8(raw).map_err(|_|MetadataError::Invalid)?;
            let manifest=Manifest::parse(text).map_err(|_|MetadataError::Invalid)?;
            manifest.validate().map_err(|_|MetadataError::Invalid)?;
            // This A2 format uses the existing managed-file policy plus
            // the generated release identity (not shipped in rootfs.pack).
            let mut paths=alloc::collections::BTreeSet::new();
            for entry in &manifest.files {
                if crate::es_administrada(&entry.path) {
                    if !native_path(&entry.path) || !paths.insert(entry.path.as_str()) {
                        return Err(MetadataError::Inventory);
                    }
                }
            }
            if manifest.find_file("etc/soso-release").is_some() {
                return Err(MetadataError::Inventory);
            }
            paths.insert("etc/soso-release");
            if paths.len()!=self.files.len() || paths.len()>super::super::history::MAX_ENTRADAS {
                return Err(MetadataError::Inventory);
            }
            for path in paths {
                let m=self.files.get(path).ok_or(MetadataError::Inventory)?;
                if m.uid==u32::MAX || m.gid==u32::MAX || m.mode&!0o777!=0 {
                    return Err(MetadataError::Invalid);
                }
                if path=="etc/soso-release" && (m.uid!=0 || m.gid!=0 || m.mode!=0o644) {
                    return Err(MetadataError::Invalid);
                }
            }
            Ok(manifest)
        }

        pub fn format(&self,manifest_bytes:&[u8])->Result<Vec<u8>,MetadataError> {
            self.check_manifest(manifest_bytes)?;
            let mut body=format!("manifest={}\n",crate::hex_of(self.manifest));
            for (path,m) in &self.files {
                body.push_str(&format!("m {} {} {:o} {} {}\n",m.uid,m.gid,m.mode,m.mtime,path));
            }
            let raw=record::frame(MAGIC,FORMAT,1,&body);
            if raw.len()>super::super::history::MAX_RECORD {return Err(MetadataError::Inventory);}
            Ok(raw)
        }

        /// Expected hashes are supplied independently; a digest calculated
        /// from the downloaded sidecar itself does not authenticate it.
        pub fn admit(raw:&[u8],manifest_bytes:&[u8],expected_manifest:Hash256,
            expected_metadata:Hash256)->Result<Self,MetadataError> {
            if raw.len()>super::super::history::MAX_RECORD
                || manifest_bytes.len()>super::super::history::MAX_RECORD
                || crate::sha256(raw)!=expected_metadata
                || crate::sha256(manifest_bytes)!=expected_manifest {
                return Err(MetadataError::Inventory);
            }
            let f=record::parse(MAGIC,FORMAT,raw).map_err(MetadataError::Record)?;
            if f.formato!=FORMAT || f.seq!=1 {return Err(MetadataError::Invalid);}
            let mut lines=f.body.lines();
            let manifest=lines.next().and_then(|l|l.strip_prefix("manifest="))
                .and_then(crate::hash::decode_hex_sha256).ok_or(MetadataError::Invalid)?;
            let mut files=BTreeMap::new();
            for line in lines {
                let mut fields=line.splitn(6,' ');
                if fields.next()!=Some("m") {return Err(MetadataError::Invalid);}
                let uid=fields.next().and_then(|v|v.parse().ok()).ok_or(MetadataError::Invalid)?;
                let gid=fields.next().and_then(|v|v.parse().ok()).ok_or(MetadataError::Invalid)?;
                let mode=fields.next().and_then(|v|u16::from_str_radix(v,8).ok()).ok_or(MetadataError::Invalid)?;
                let mtime=fields.next().and_then(|v|v.parse().ok()).ok_or(MetadataError::Invalid)?;
                let path=fields.next().ok_or(MetadataError::Invalid)?;
                if !native_path(path) {return Err(MetadataError::Invalid);}
                if files.insert(path.into(),FileMetadata{uid,gid,mode,mtime}).is_some() {
                    return Err(MetadataError::Duplicate);
                }
            }
            let m=Self{manifest,files};
            if m.format(manifest_bytes)?.as_slice()!=raw {return Err(MetadataError::Invalid);}
            Ok(m)
        }

        /// Validate the changed entries against the target release. The
        /// planner separately proves completeness of unchanged/removed
        /// files against the previous installed inventory.
        pub fn validate_transaction(&self,manifest_bytes:&[u8],j:&Journal,
            metadata:&NativeMetadata)->Result<(),MetadataError> {
            let manifest=self.check_manifest(manifest_bytes)?;
            metadata.validate(j)?;
            metadata.verify_manifest(manifest_bytes)?;
            if j.version_nueva!=manifest.version_raw
                || !j.kernel_nuevo.as_ref().is_some_and(|k|
                    k.size==manifest.kernel_size && k.hash==manifest.kernel_hash) {
                return Err(MetadataError::Inventory);
            }
            for entry in &j.entradas {
                let path=entry.path.as_str();
                if path=="etc/soso-release" {
                    if entry.accion!=Accion::Reemplazar
                        || metadata.after(path)!=self.files.get(path) {
                        return Err(MetadataError::Inventory);
                    }
                    continue;
                }
                match (entry.accion,manifest.find_file(path),entry.nuevo.as_ref()) {
                    (Accion::Borrar,None,None)=>{},
                    (Accion::Crear|Accion::Reemplazar,Some(file),Some(c))
                        if c.size==file.size && c.hash==file.hash_hex
                            && metadata.after(path)==self.files.get(path)=>{},
                    _=>return Err(MetadataError::Inventory),
                }
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(feature = "full")]
    #[test]
    fn confirmed_inventory_rejects_omitted_unchanged_files_and_forged_journal(){
        use super::release::{ReleaseMetadata,verify_confirmed_inventory,verify_application_inventory};
        use super::super::{TxnState,TxnId,bootrec::{BootRecord,BoundBootRecord,Decision},
            native_plan::{self,FileImage},journal::{Contenido,Progreso}};
        let image=|bytes:&[u8],mode:u16,mtime:u64|FileImage{
            content:Contenido::de(bytes),metadata:FileMetadata{uid:0,gid:0,mode,mtime}};
        let kernel=crate::hex_sha256(b"kernel");
        let file=crate::hex_sha256(b"same");
        let raw_manifest=format!("SOSOREL v1\nversion=1.1.0\nbuild=test\nfecha=now\nkernel {kernel} 6\npack {file} 4\nf {file} 0 4 bin/app\n");
        let manifest=raw_manifest.as_bytes();
        let old=image(b"version=1.0.0\n",0o644,1);
        let same=image(b"same",0o755,2);
        let empty=image(b"",0o644,3);
        let updater=image(b"updater",0o755,4);
        let removed=image(b"obsolete",0o644,5);
        let before=BTreeMap::from([("etc/soso-release".into(),old),
            ("bin/app".into(),same.clone()),("bin/empty".into(),empty.clone()),
            ("bin/soso-update".into(),updater.clone()),("lib/old".into(),removed)]);
        let release=ReleaseMetadata::new(manifest,BTreeMap::from([
            ("bin/app".into(),FileMetadata{mtime:100,..same.metadata}),
            ("etc/soso-release".into(),FileMetadata{uid:0,gid:0,mode:0o644,mtime:10})])).unwrap();
        let release_raw=release.format(manifest).unwrap();
        let identity=format!("version=1.1.0\nbuild=test\nfecha=now\nkernel={kernel}\n");
        let live=BTreeMap::from([("etc/soso-release".into(),image(identity.as_bytes(),0o644,10)),
            ("bin/app".into(),same),("bin/empty".into(),empty),("bin/soso-update".into(),updater)]);
        let plan=native_plan::build(TxnId::from_manifest(manifest),"1.1.0","1.0.0",
            Contenido::de(b"kernel"),Contenido::de(b"old kernel"),&before,&live).unwrap();
        let mut j=plan.journal;
        j.estado=TxnState::Confirmado;j.seq=9;
        for e in &mut j.entradas{e.progreso=Progreso::Aplicado;}
        let transaction=plan.metadata.format(&j).unwrap();
        let mut decision=BootRecord::nuevo(Decision::Confirmado,j.id,"1.1.0","1.0.0",7).con_punto(j.id);
        decision.elevar_suelo("1.0.0").unwrap();
        let bound=BoundBootRecord::new(decision.clone(),crate::sha256(&release_raw),
            crate::sha256(&transaction)).unwrap();
        let verify=|j:&super::super::journal::Journal,b:&BTreeMap<String,FileImage>,
            l:&BTreeMap<String,FileImage>|verify_confirmed_inventory(&bound,j,manifest,&release_raw,&transaction,b,l);
        assert!(verify(&j,&before,&live).is_ok());
        let mut armed=decision.clone();armed.decision=Decision::Armado;
        let armed=BoundBootRecord::new(armed,crate::sha256(&release_raw),crate::sha256(&transaction)).unwrap();
        let check=|j:&super::super::journal::Journal,l:&BTreeMap<String,FileImage>|
            verify_application_inventory(&armed,j,manifest,&release_raw,&transaction,&before,l);
        let mut pending=j.clone();pending.estado=TxnState::Preparado;
        for e in &mut pending.entradas{e.progreso=Progreso::Respaldado;}
        assert!(check(&pending,&before).is_ok());
        assert!(check(&pending,&live).is_err());
        pending.estado=TxnState::Armado;
        assert!(check(&pending,&before).is_ok());
        pending.estado=TxnState::Aplicando;
        let image_after=|path:&str,map:&mut BTreeMap<String,FileImage>|{
            if let Some(value)=live.get(path){map.insert(path.into(),value.clone());}
            else{map.remove(path);}
        };
        let mut partial=before.clone();
        let first=pending.entradas[0].path.clone();
        let second=pending.entradas[1].path.clone();
        image_after(&second,&mut partial);
        assert!(check(&pending,&partial).is_err());
        partial=before.clone();image_after(&first,&mut partial);
        assert!(check(&pending,&partial).is_ok());
        assert!(check(&pending,&live).is_err());
        pending.entradas[0].progreso=Progreso::Aplicado;
        assert!(check(&pending,&before).is_err());
        assert!(check(&pending,&partial).is_ok());
        image_after(&second,&mut partial);
        assert!(check(&pending,&partial).is_ok());
        pending.entradas[1].progreso=Progreso::Aplicado;
        pending.estado=TxnState::Probando;
        assert!(check(&pending,&live).is_ok());
        partial.remove("bin/app");
        assert!(check(&pending,&partial).is_err());
        pending.estado=TxnState::Aplicando;
        pending.entradas[0].progreso=Progreso::Respaldado;
        assert!(check(&pending,&live).is_err());
        let mut wrong=live.clone();wrong.remove("bin/app");
        assert!(verify(&j,&before,&wrong).is_err());
        wrong=live.clone();wrong.get_mut("bin/app").unwrap().metadata.mode=0o644;
        assert!(verify(&j,&before,&wrong).is_err());
        wrong=live.clone();wrong.insert("lib/old".into(),before["lib/old"].clone());
        assert!(verify(&j,&before,&wrong).is_err());
        wrong=live.clone();wrong.insert("bin/extra".into(),image(b"x",0o755,1));
        assert!(verify(&j,&before,&wrong).is_err());
        let mut wrong_j=j.clone();wrong_j.estado=TxnState::Probando;
        assert!(verify(&wrong_j,&before,&live).is_err());
        // A self-consistent sidecar which omits the deletion still
        // cannot certify the complete measured before/after pair.
        let mut omitted=j.clone();omitted.entradas.retain(|e|e.path!="lib/old");
        let sidecar=NativeMetadata::new(&omitted,
            BTreeMap::from([("etc/soso-release".into(),before["etc/soso-release"].metadata)]),
            BTreeMap::from([("etc/soso-release".into(),live["etc/soso-release"].metadata)])).unwrap()
            .format(&omitted).unwrap();
        let forged=BoundBootRecord::new(decision,crate::sha256(&release_raw),crate::sha256(&sidecar)).unwrap();
        assert!(verify_confirmed_inventory(&forged,&omitted,manifest,&release_raw,&sidecar,&before,&live).is_err());
    }

    #[cfg(feature = "full")]
    #[test]
    fn publisher_metadata_requires_trusted_digests_and_exact_target_entries() {
        use super::release::ReleaseMetadata;
        use super::super::{TxnState,journal::{Journal,Entrada,Accion,Contenido,Progreso}};
        let kernel=crate::hex_sha256(b"kernel");
        let file=crate::hex_sha256(b"new");
        let raw_manifest=format!("SOSOREL v1\nversion=1.1.0\nbuild=test\nfecha=now\nkernel {kernel} 6\npack {file} 3\nf {file} 0 3 bin/app\n");
        let manifest=raw_manifest.as_bytes();
        let m=FileMetadata{uid:0,gid:0,mode:0o755,mtime:10};
        let identity=FileMetadata{mode:0o644,..m};
        let files=BTreeMap::from([("bin/app".into(),m),("etc/soso-release".into(),identity)]);
        let release=ReleaseMetadata::new(manifest,files.clone()).unwrap();
        let raw=release.format(manifest).unwrap();
        let admitted=ReleaseMetadata::admit(&raw,manifest,crate::sha256(manifest),crate::sha256(&raw)).unwrap();
        assert_eq!(admitted,release);
        assert!(ReleaseMetadata::admit(&raw,manifest,[0;32],crate::sha256(&raw)).is_err());
        assert!(ReleaseMetadata::admit(&raw,manifest,crate::sha256(manifest),[0;32]).is_err());
        let mut missing=files.clone();missing.remove("bin/app");
        assert!(ReleaseMetadata::new(manifest,missing).is_err());
        let mut extra=files;extra.insert("home/user/data".into(),m);
        assert!(ReleaseMetadata::new(manifest,extra).is_err());
        let mut j=Journal::nuevo(TxnId::from_manifest(manifest),"1.1.0","1.0.0");
        j.estado=TxnState::Armado;j.seq=1;
        j.kernel_nuevo=Some(Contenido{size:6,hash:kernel});
        let old=Contenido{size:3,hash:crate::hex_sha256(b"old")};
        j.kernel_anterior=Some(old.clone());
        j.entradas.push(Entrada{path:"bin/app".into(),accion:Accion::Reemplazar,
            progreso:Progreso::Respaldado,respaldo:Some(old),nuevo:Some(Contenido{size:3,hash:file})});
        let before=BTreeMap::from([("bin/app".into(),identity)]);
        let meta=NativeMetadata::new(&j,before.clone(),BTreeMap::from([("bin/app".into(),m)])).unwrap();
        assert!(admitted.validate_transaction(manifest,&j,&meta).is_ok());
        use super::super::bootrec::{BootRecord,Decision};
        let mut decision=BootRecord::nuevo(Decision::Armado,j.id,"1.1.0","1.0.0",2).con_punto(j.id);
        decision.elevar_suelo("1.0.0").unwrap();
        let transaction=meta.format(&j).unwrap();
        let bound=super::release::bind_armed_decision(decision.clone(),&j,manifest,&raw,
            &transaction,crate::sha256(manifest),crate::sha256(&raw)).unwrap();
        assert_eq!(bound.release_metadata_digest(),crate::sha256(&raw));
        assert_eq!(bound.verify_inventory(&j,&transaction).unwrap(),meta);
        let wrong=NativeMetadata::new(&j,before,BTreeMap::from([("bin/app".into(),identity)])).unwrap();
        assert!(admitted.validate_transaction(manifest,&j,&wrong).is_err());
        assert!(super::release::bind_armed_decision(decision,&j,manifest,&raw,
            &wrong.format(&j).unwrap(),crate::sha256(manifest),crate::sha256(&raw)).is_err());
        // A retry of the same release: own identity, same admission.
        let mut again=j.clone();again.id=TxnId::for_attempt(manifest,1);
        let plain=NativeMetadata::new(&again,BTreeMap::from([("bin/app".into(),identity)]),
            BTreeMap::from([("bin/app".into(),m)])).unwrap();
        for n in [0,2] {
            let wrong=plain.clone().with_attempt(n);
            assert!(wrong.verify_manifest(manifest).is_err());
            assert!(admitted.validate_transaction(manifest,&again,&wrong).is_err());
        }
        let retry=plain.with_attempt(1);
        assert!(admitted.validate_transaction(manifest,&again,&retry).is_ok());
        assert!(retry.verify_manifest(b"another").is_err());
        assert!(!transaction.windows(8).any(|w|w==b"attempt="));
        let bytes=retry.format(&again).unwrap();
        assert_eq!(NativeMetadata::parse(&bytes,&again).unwrap(),retry);
        // Only the canonical form of the number is accepted.
        let text=core::str::from_utf8(&bytes).unwrap();
        let body=&text[text.find("id=").unwrap()..];
        let body=&body[..body.rfind("sum=").unwrap()];
        assert_eq!(record::frame(NATIVE_MAGIC,NATIVE_FORMAT,1,body),bytes);
        for bad in ["attempt=0\n","attempt=01\n","attempt=+1\n","attempt=\n"] {
            let forged=record::frame(NATIVE_MAGIC,NATIVE_FORMAT,1,&body.replace("attempt=1\n",bad));
            assert!(NativeMetadata::parse(&forged,&again).is_err());
        }
        let mut altered=raw.clone();altered[0]^=1;
        assert!(ReleaseMetadata::admit(&altered,manifest,crate::sha256(manifest),crate::sha256(&raw)).is_err());
    }

    use crate::txn::journal::{Accion,Contenido,Progreso};
    fn native_fixture()->(super::super::journal::Journal,BTreeMap<String,FileMetadata>,BTreeMap<String,FileMetadata>) {
        use super::super::{journal::Journal,TxnState};
        let id=TxnId::from_manifest(b"native metadata");
        let mut j=Journal::nuevo(id,"1.2.0","1.1.0");
        j.estado=TxnState::Armado;
        j.seq=2;
        let old=Contenido{size:1,hash:crate::hex_sha256(b"a")};
        let new=Contenido{size:1,hash:crate::hex_sha256(b"b")};
        j.kernel_anterior=Some(old.clone());
        j.kernel_nuevo=Some(new.clone());
        for (path,accion,respaldo,nuevo) in [
            ("bin/new",Accion::Crear,None,Some(new.clone())),
            ("bin/replace",Accion::Reemplazar,Some(old.clone()),Some(new)),
            ("lib/remove",Accion::Borrar,Some(old),None),
        ] {
            j.entradas.push(Entrada{path:path.into(),accion,respaldo,nuevo,progreso:Progreso::Respaldado});
        }
        let m=FileMetadata{uid:7,gid:9,mode:0o755,mtime:100};
        let n=FileMetadata{uid:0,gid:0,mode:0o644,mtime:200};
        let before=BTreeMap::from([("bin/replace".into(),m),("lib/remove".into(),n)]);
        let after=BTreeMap::from([("bin/new".into(),m),("bin/replace".into(),n)]);
        (j,before,after)
    }

    #[test]
    fn native_metadata_roundtrip_and_resume() {
        let (mut j,before,after)=native_fixture();
        let m=NativeMetadata::new(&j,before,after).unwrap();
        let raw=m.format(&j).unwrap();
        assert_eq!(NativeMetadata::parse(&raw,&j).unwrap(),m);
        assert!(m.before("bin/new").is_none());
        assert!(m.after("lib/remove").is_none());
        j.estado=super::super::TxnState::Aplicando;
        j.seq+=2;
        j.entradas[0].progreso=Progreso::Aplicado;
        assert_eq!(NativeMetadata::parse(&raw,&j).unwrap(),m);
        j.entradas[0].nuevo.as_mut().unwrap().hash=crate::hex_sha256(b"c");
        assert!(NativeMetadata::parse(&raw,&j).is_err());
    }

    #[test]
    fn native_metadata_rejects_missing_extra_and_local_paths() {
        let (mut j,mut before,after)=native_fixture();
        let m=before.remove("lib/remove").unwrap();
        assert!(NativeMetadata::new(&j,before.clone(),after.clone()).is_err());
        before.insert("lib/remove".into(),m);
        before.insert("etc/wifi.conf".into(),m);
        assert!(NativeMetadata::new(&j,before.clone(),after.clone()).is_err());
        before.remove("etc/wifi.conf");
        let valid=NativeMetadata::new(&j,before.clone(),after.clone()).unwrap();
        let raw=valid.format(&j).unwrap();
        j.entradas[2].path="etc/wifi.conf".into();
        before.remove("lib/remove");
        before.insert("etc/wifi.conf".into(),m);
        assert!(NativeMetadata::new(&j,before,after).is_err());
        assert!(NativeMetadata::parse(&raw,&j).is_err());
    }

    #[test]
    fn metadata_roundtrip_and_inventory() {
        let id=TxnId::from_manifest(b"release");
        let mut files=BTreeMap::new();
        files.insert("bin/my tool".into(),FileMetadata{uid:42,gid:7,mode:0o751,mtime:123});
        let m=BackupMetadata{id,files};
        let raw=m.format().unwrap();
        assert_eq!(BackupMetadata::parse(&raw).unwrap(),m);
        let entry=Entrada{accion:Accion::Borrar,progreso:Progreso::Respaldado,path:"bin/my tool".into(),nuevo:None,
            respaldo:Some(Contenido{size:1,hash:"0".repeat(64)})};
        assert!(m.validate(id,core::slice::from_ref(&entry)).is_ok());
        assert!(m.validate(TxnId::from_manifest(b"other"),core::slice::from_ref(&entry)).is_err());
        assert!(m.validate(id,&[]).is_err());
        let mut bad=raw;bad[0]^=1;
        assert!(BackupMetadata::parse(&bad).is_err());
    }
    #[test]
    fn rejects_duplicate_invalid_and_unknown_lines() {
        let id=TxnId::from_manifest(b"release");
        for lines in ["m 0 0 644 0 bin/x\nm 0 0 644 0 bin/x\n",
            "m 0 0 10000 0 bin/x\n","m 0 0 644 0 bin/../x\n",
            "m 0 0 644 0 bin/./x\n","unknown=1\n"] {
            let raw=record::frame(MAGIC,FORMAT,1,&format!("id={}\n{lines}",id.to_hex()));
            assert!(BackupMetadata::parse(&raw).is_err());
        }
    }
}
