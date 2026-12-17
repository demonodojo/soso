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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::txn::journal::{Accion,Contenido,Progreso};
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
