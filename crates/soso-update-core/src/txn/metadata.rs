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
    if j.entradas.is_empty() || j.entradas.len()>16384 {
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
        let m=Self{id:j.id,inventory:inventory_hash(j)?,before,after};
        m.validate(j)?;
        Ok(m)
    }
    pub fn id(&self)->TxnId {self.id}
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
        let mut body=format!("id={}\ninventory={}\n",self.id.to_hex(),self.inventory);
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
        let inventory=lines.next().and_then(|l|l.strip_prefix("inventory="))
            .ok_or(MetadataError::Invalid)?.into();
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
        let m=Self{id,inventory,before,after};
        m.validate(j)?;
        // Reject noncanonical forms and unexpected fields, even with valid CRC.
        if m.format(j)?.as_slice()!=raw {return Err(MetadataError::Invalid);}
        Ok(m)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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
