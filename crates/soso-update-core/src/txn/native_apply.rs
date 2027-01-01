//! Native root-only application/reversal. The legacy entry point admits
//! only replacement. Explicit metadata-aware admission can also model
//! creation and deletion of regular files with exact before/after metadata.
//! The caller holds exclusive root ownership and independently verifies
//! the actual running and retained EFI kernel. No ESP writes here.
use alloc::{format, string::String, vec::Vec};
use super::{
    aplicador::{self, De, Sistema, Fallo},
    bootrec::{BootRecord, Decision}, history::{self, Reader},
    journal::{Accion, Contenido, Journal, Progreso}, punto::Punto,
    metadata::{FileMetadata, NativeMetadata},
    reconcile::{reconcile, EstadoEsp, EstadoJournal, Recuperacion}, TxnState,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction { Apply, Revert }

/// Immutable publisher inputs staged before the format-4 Armado decision.
pub const NATIVE_MANIFEST_NAME:&str="manifest.native.rec";
pub const NATIVE_RELEASE_METADATA_NAME:&str="metadata.release.rec";
pub const NATIVE_RELEASE_DIGEST_NAME:&str="metadata.release.sha256";
pub const NATIVE_TRANSACTION_METADATA_NAME:&str="metadata.native.rec";
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error { Decision, Journal, Point, Kernel, Unsupported, Limit, Evidence(String), Io, Apply(Fallo) }

/// Each mutation must be a durable CoW publication. Reads must reject
/// aliases and special files and enforce max before allocation. The
/// implementation must hold exclusivity across the entire call.
pub trait Store: Reader {
    fn active(&mut self, path:&str,max:usize)->Result<Option<Vec<u8>>,()>;
    fn replace_existing(&mut self,path:&str,data:&[u8])->Result<(),()>;
    fn save_copy(&mut self,path:&str,data:&[u8])->Result<(),()>;
    fn fence_uncertain(&mut self);
    /// Metadata-aware backends must measure a regular, unaliased file and its
    /// metadata in one consistent snapshot, in bounded chunks; None means the path is absent
    /// with an existing valid parent, never an unreadable or aliased path.
    fn active_image(&mut self,_path:&str,_max:u64)->Result<Option<FileImage>,()> {Err(())}
    /// Atomically compare the complete old image and publish the new image
    /// or absence in one durable CoW transaction, with the same parent and
    /// no links, ACL loss, or unrelated inode changes. No partial metadata
    /// updates may become visible after a cut. Unsupported backends fail.
    /// The new bytes come from a retained copy in the operation directory
    /// (absolute path): the backend copies them in bounded chunks and must
    /// abandon the transaction unless what it copied is exactly the image.
    fn publish_image(&mut self,_path:&str,_expected:Option<&FileImage>,
        _target:Option<(&str,&FileImage)>)->Result<(),()> {Err(())}
}

/// Measured identity of a file, never its bytes.
pub use super::native_plan::FileImage;

fn image_matches(image:Option<&FileImage>,content:Option<&Contenido>,
    metadata:Option<&FileMetadata>)->bool {
    match (image,content,metadata) {
        (None,None,None)=>true,
        (Some(i),Some(c),Some(m))=>i.metadata==*m && i.content==*c,
        _=>false,
    }
}
/// Largest size the journal allows for a path in either generation.
fn image_bound(e:&super::journal::Entrada)->u64 {
    e.respaldo.iter().chain(&e.nuevo).map(|c|c.size).max().unwrap_or(0)
}
fn matches(data:&[u8], c:&Contenido)->bool {
    data.len() as u64==c.size && crate::hex_sha256(data)==c.hash
}
/// Only the content-only entry point loads whole files; the allocation is the
/// backend's, and fails cleanly if it does not fit.
fn in_memory(c:&Contenido)->Result<usize,Error> {
    usize::try_from(c.size).map_err(|_|Error::Limit)
}
fn copies(store:&mut impl Store,base:&str)->Result<[Option<Vec<u8>>;2],Error> {
    Ok([
        store.read(&format!("{base}/diario.0"),history::MAX_RECORD).map_err(|_|Error::Io)?,
        store.read(&format!("{base}/diario.1"),history::MAX_RECORD).map_err(|_|Error::Io)?,
    ])
}
fn select(c:&[Option<Vec<u8>>;2])->Result<Journal,Error> {
    Journal::pick_native([c[0].as_deref(),c[1].as_deref()]).map_err(|_|Error::Journal)
}
fn source(base:&str,de:De,path:&str)->String {
    let dir=match de {De::Preparado=>"etapa",De::Respaldo=>"respaldo"};
    format!("{base}/{dir}/{path}")
}
fn release_matches(record:&BootRecord,bytes:&[u8],forward:bool)->bool {
    let mut r=record.clone();
    r.decision=if forward {Decision::Confirmado} else {Decision::Revertido};
    crate::boot_guard::native_root_release(Some(&r),bytes).is_ok()
}

/// Admit exactly one operation for this first native writer. Validate
/// every stage, backup and active file before the first mutation.
/// Already marked progress must correspond to the actual durable bytes;
/// unmarked work may be old or new (cut between file and journal).
fn preflight<S:Store>(store:&mut S,record:&BootRecord,guid:&str,
    active_kernel:&Contenido,retained_kernel:&Contenido,dir:Direction,
    metadata:Option<&NativeMetadata>)->Result<(String,Journal),Error>
{
    if record.dir!=record.id.dir() || record.punto!=Some(record.id)
        || record.seq.checked_add(2).is_none_or(|n|n==u64::MAX)
        || !record.permite_version(&record.version_anterior)
        || !record.permite_version(&record.version_nueva) {
        return Err(Error::Decision);
    }
    let dirs=store.directories().map_err(|_|Error::Io)?;
    // The metadata-aware path certifies the operation named by the decision
    // and tolerates others beside it; the content-only one never did.
    if !dirs.contains(&record.dir) || (metadata.is_none() && dirs.len()!=1) {return Err(Error::Unsupported);}
    let base=format!("{}/{}",history::BASE,record.dir);
    let j=select(&copies(store,&base)?)?;
    if j.id!=record.id || j.version_nueva!=record.version_nueva
        || j.version_anterior!=record.version_anterior {
        return Err(Error::Journal);
    }
    let action=reconcile(&EstadoEsp::Registro(record.clone()),&EstadoJournal::Diario(j.clone()));
    let allowed=match dir {
        Direction::Apply=>record.decision==Decision::Armado && action==Recuperacion::Aplicar(j.id),
        Direction::Revert=>record.decision==Decision::Revertir && action==Recuperacion::Revertir(j.id),
    };
    if !allowed {return Err(Error::Decision);}
    let kernel=if dir==Direction::Apply {&j.kernel_nuevo} else {&j.kernel_anterior};
    if kernel.as_ref()!=Some(active_kernel) || j.kernel_anterior.as_ref()!=Some(retained_kernel)
        || active_kernel.size==0 || retained_kernel.size==0
        || active_kernel.size>crate::UPD_KERNEL_SLOT_SIZE as u64
        || retained_kernel.size>crate::UPD_KERNEL_SLOT_SIZE as u64 {
        return Err(Error::Kernel);
    }
    let p=store.read(&format!("{base}/punto.rec"),history::MAX_RECORD)
        .map_err(|_|Error::Io)?.ok_or(Error::Point)?;
    Punto::parse(&p).map_err(|_|Error::Point)?.validar_inventario_nativo(&j,guid)
        .map_err(|_|Error::Point)?;
    if j.entradas.is_empty() || j.entradas.len()>history::MAX_ENTRADAS || j.format().len()>history::MAX_RECORD {
        return Err(Error::Limit);
    }
    let raw=store.read(&format!("{base}/metadata.native.rec"),history::MAX_RECORD)
        .map_err(|_|Error::Io)?;
    match (metadata,raw.as_deref()) {
        (Some(m),Some(raw))=>{
            m.validate(&j).map_err(|_|Error::Journal)?;
            if NativeMetadata::parse(raw,&j).map_err(|_|Error::Journal)?!=*m {
                return Err(Error::Journal);
            }
        }
        // Even a replacement-only A2 transaction must not silently use
        // the content-only path while a metadata sidecar is present.
        (None,Some(_))=>return Err(Error::Unsupported),
        (Some(_),None)=>return Err(Error::Journal),
        (None,None)=>{},
    }
    let mut has_release=false;
    for e in &j.entradas {
        // Keep the content-only API restricted to replacements.
        if (metadata.is_none() && e.accion!=Accion::Reemplazar)
            || e.path==super::native_publish::guest_fixture::ROOT_MARKER {
            return Err(Error::Unsupported);
        }
        let old=e.respaldo.as_ref();
        let new=e.nuevo.as_ref();
        for (de,c,forward) in [(De::Respaldo,old,false),(De::Preparado,new,true)] {
            if let Some(c)=c {
                let path=source(&base,de,&e.path);
                let copy=store.measure(&path,c.size)
                    .map_err(|_|Error::Io)?.ok_or_else(||Error::Evidence(e.path.clone()))?;
                if copy!=*c {return Err(Error::Evidence(e.path.clone()));}
                if e.path=="etc/soso-release" {
                    let bytes=store.read(&path,4096)
                        .map_err(|_|Error::Io)?.ok_or_else(||Error::Evidence(e.path.clone()))?;
                    if !matches(&bytes,c) || !release_matches(record,&bytes,forward) {
                        return Err(Error::Evidence(e.path.clone()));
                    }
                }
            }
        }
        if e.path=="etc/soso-release" {
            if e.accion!=Accion::Reemplazar || old.is_none() || new.is_none() {
                return Err(Error::Unsupported);
            }
            has_release=true;
        }
        let (old_ok,new_ok)=if let Some(m)=metadata {
            let active=store.active_image(&e.path,image_bound(e)).map_err(|_|Error::Io)?;
            (image_matches(active.as_ref(),old,m.before(&e.path)),
             image_matches(active.as_ref(),new,m.after(&e.path)))
        } else {
            let old=old.ok_or(Error::Journal)?;
            let new=new.ok_or(Error::Journal)?;
            let active=store.active(&e.path,in_memory(old)?.max(in_memory(new)?))
                .map_err(|_|Error::Io)?.ok_or_else(||Error::Evidence(e.path.clone()))?;
            (matches(&active,old),matches(&active,new))
        };
        if !(old_ok || new_ok)
            || (dir==Direction::Apply && e.progreso==Progreso::Aplicado && !new_ok)
            || (dir==Direction::Revert && e.progreso==Progreso::Restaurado && !old_ok)
            || (matches!(j.estado,TxnState::Preparado|TxnState::Armado) && !old_ok) {
            return Err(Error::Evidence(e.path.clone()));
        }
    }
    let release=store.active("etc/soso-release",4096).map_err(|_|Error::Io)?
        .ok_or_else(||Error::Evidence("etc/soso-release".into()))?;
    if !(release_matches(record,&release,false) || release_matches(record,&release,true))
        || (record.version_anterior!=record.version_nueva && !has_release) {
        return Err(Error::Evidence("etc/soso-release".into()));
    }
    Ok((base,j))
}

struct Adapter<'a,S> { store:&'a mut S, base:String, durable:Journal, touched:bool,
    metadata:Option<&'a NativeMetadata> }
impl<S:Store> Adapter<'_,S> {
    fn mutate_image(&mut self,path:&str,copy:Option<(&str,&Contenido)>)->Result<(),()> {
        let m=self.metadata.ok_or(())?;
        let e=self.durable.entradas.iter().find(|e|e.path==path).ok_or(())?;
        let old=e.respaldo.as_ref();
        let new=e.nuevo.as_ref();
        let (want,meta)=match self.durable.estado {
            TxnState::Aplicando=>(new,m.after(path)),
            TxnState::Revirtiendo=>(old,m.before(path)),
            _=>return Err(()),
        };
        let target=match (copy,want,meta) {
            (Some((from,d)),Some(c),Some(m)) if d==c=>
                Some((from,FileImage{content:c.clone(),metadata:*m})),
            (None,None,None)=>None,
            _=>return Err(()),
        };
        let bound=image_bound(e);
        let current=self.store.active_image(path,bound)?;
        if image_matches(current.as_ref(),want,meta) {return Ok(());}
        if !image_matches(current.as_ref(),old,m.before(path))
            && !image_matches(current.as_ref(),new,m.after(path)) {return Err(());}
        self.touched=true;
        self.store.publish_image(path,current.as_ref(),target.as_ref().map(|(from,image)|(*from,image)))?;
        let actual=self.store.active_image(path,bound)?;
        if !image_matches(actual.as_ref(),want,meta) {return Err(());}
        Ok(())
    }
}
impl<S:Store> Sistema for Adapter<'_,S> {
    fn leer(&mut self,de:De,path:&str)->Option<Vec<u8>> {
        let e=self.durable.entradas.iter().find(|e|e.path==path)?;
        let c=match de {De::Preparado=>e.nuevo.as_ref()?,De::Respaldo=>e.respaldo.as_ref()?};
        self.store.read(&source(&self.base,de,path),in_memory(c).ok()?).ok().flatten()
    }
    fn medir(&mut self,de:De,path:&str)->Option<Contenido> {
        let e=self.durable.entradas.iter().find(|e|e.path==path)?;
        let c=match de {De::Preparado=>e.nuevo.as_ref()?,De::Respaldo=>e.respaldo.as_ref()?};
        self.store.measure(&source(&self.base,de,path),c.size).ok().flatten()
    }
    fn poner(&mut self,de:De,path:&str,c:&Contenido)->Result<(),Fallo> {
        if self.metadata.is_none() {return aplicador::poner_en_memoria(self,de,path,c);}
        aplicador::comprobar(self,de,path,c)?;
        let from=source(&self.base,de,path);
        self.mutate_image(path,Some((&from,c))).map_err(|_|Fallo::Escritura(path.into()))
    }
    fn escribir(&mut self,path:&str,data:&[u8])->Result<(),()> {
        // Metadata-aware operations publish through poner, never raw bytes.
        if self.metadata.is_some() {return Err(());}
        let e=self.durable.entradas.iter().find(|e|e.path==path).ok_or(())?;
        let old=e.respaldo.as_ref().ok_or(())?;
        let new=e.nuevo.as_ref().ok_or(())?;
        let want=if self.durable.estado==TxnState::Revirtiendo {old} else if self.durable.estado==TxnState::Aplicando {new} else {return Err(());};
        if !matches(data,want) {return Err(());}
        let current=self.store.active(path,in_memory(old).map_err(|_|())?.max(in_memory(new).map_err(|_|())?))?.ok_or(())?;
        if matches(&current,want) {return Ok(());}
        if !matches(&current,old) && !matches(&current,new) {return Err(());}
        self.touched=true;
        self.store.replace_existing(path,data)?;
        let actual=self.store.active(path,data.len())?.ok_or(())?;
        if actual!=data {return Err(());}
        Ok(())
    }
    fn borrar(&mut self,path:&str)->Result<(),()> {self.mutate_image(path,None)}
    fn guardar_diario(&mut self,j:&Journal)->Result<(),()> {
        let c=copies(self.store,&self.base).map_err(|_|())?;
        if select(&c).map_err(|_|())?!=self.durable {return Err(());}
        let bytes=j.prepare_native_advance([c[0].as_deref(),c[1].as_deref()]).map_err(|_|())?;
        if bytes.len()>history::MAX_RECORD {return Err(());}
        let index=(j.seq%2) as usize;
        let path=format!("{}/diario.{index}",self.base);
        self.touched=true;
        self.store.save_copy(&path,&bytes)?;
        let after=copies(self.store,&self.base).map_err(|_|())?;
        if after[index].as_deref()!=Some(bytes.as_slice()) || after[1-index]!=c[1-index]
            || select(&after).map_err(|_|())?!=*j {return Err(());}
        self.durable=j.clone();
        Ok(())
    }
}

/// Root-only completion. Apply returns Probando, reverse Revertido.
/// No normal boot is authorized by this result. A failed operation
/// after any mutation fences this Store; restart must re-read copies.
pub fn run<S:Store>(store:&mut S,record:&BootRecord,guid:&str,active_kernel:&Contenido,
    retained_kernel:&Contenido,direction:Direction)->Result<Journal,Error>
{
    run_inner(store,record,guid,active_kernel,retained_kernel,direction,None)
}

/// Experimental metadata-aware entry point. The caller must independently
/// authenticate both the manifest and metadata and provide a backend with
/// atomic image mutations. No existing A1 caller opts into this contract.
pub fn run_with_metadata<S:Store>(store:&mut S,record:&BootRecord,guid:&str,
    active_kernel:&Contenido,retained_kernel:&Contenido,direction:Direction,
    metadata:&NativeMetadata)->Result<Journal,Error> {
    run_inner(store,record,guid,active_kernel,retained_kernel,direction,Some(metadata))
}

/// no_std early-boot half of A2 admission. Publisher semantics are checked
/// by soso-update before arming; the kernel rechecks the exact manifest,
/// release-sidecar and transaction-sidecar hashes bound into EFI before
/// applying anything. It needs no full manifest parser in the kernel.
pub fn run_bound_with_inventory<S:Store>(store:&mut S,
    bound:&super::bootrec::BoundBootRecord,guid:&str,
    active_kernel:&Contenido,retained_kernel:&Contenido,direction:Direction,
    manifest_bytes:&[u8],release_metadata_raw:&[u8],transaction_metadata_raw:&[u8])
    ->Result<Journal,Error>
{
    let record=bound.decision();
    let base=format!("{}/{}",history::BASE,record.dir);
    let journal=select(&copies(store,&base)?)?;
    if journal.id!=record.id || journal.version_nueva!=record.version_nueva
        || journal.version_anterior!=record.version_anterior
        || crate::sha256(release_metadata_raw)!=bound.release_metadata_digest() {
        return Err(Error::Journal);
    }
    let stored=store.read(&format!("{base}/{NATIVE_TRANSACTION_METADATA_NAME}"),history::MAX_RECORD)
        .map_err(|_|Error::Io)?.ok_or(Error::Journal)?;
    if stored.as_slice()!=transaction_metadata_raw {return Err(Error::Journal);}
    let metadata=bound.verify_inventory(&journal,transaction_metadata_raw)
        .map_err(|_|Error::Journal)?;
    metadata.verify_manifest(manifest_bytes).map_err(|_|Error::Journal)?;
    run_with_metadata(store,record,guid,active_kernel,retained_kernel,direction,&metadata)
}

/// A2 entry point: the decision must have been selected from the durable
/// format-4 EFI image. Both release and per-installation metadata are
/// checked against the exact manifest identity and digests before any root
/// mutation. The old A1/legacy entry points remain separate.
#[cfg(feature = "full")]
pub fn run_bound_with_release<S:Store>(store:&mut S,
    bound:&super::bootrec::BoundBootRecord,guid:&str,
    active_kernel:&Contenido,retained_kernel:&Contenido,direction:Direction,
    manifest_bytes:&[u8],release_metadata_raw:&[u8],transaction_metadata_raw:&[u8])
    ->Result<Journal,Error>
{
    let record=bound.decision();
    let base=format!("{}/{}",history::BASE,record.dir);
    let journal=select(&copies(store,&base)?)?;
    if journal.id!=record.id || journal.version_nueva!=record.version_nueva
        || journal.version_anterior!=record.version_anterior {
        return Err(Error::Journal);
    }
    let stored=store.read(&format!("{base}/metadata.native.rec"),history::MAX_RECORD)
        .map_err(|_|Error::Io)?.ok_or(Error::Journal)?;
    if stored.as_slice()!=transaction_metadata_raw {return Err(Error::Journal);}
    let metadata=bound.verify_inventory(&journal,transaction_metadata_raw)
        .map_err(|_|Error::Journal)?;
    let release=super::metadata::release::ReleaseMetadata::admit(
        release_metadata_raw,manifest_bytes,crate::sha256(manifest_bytes),bound.release_metadata_digest())
        .map_err(|_|Error::Journal)?;
    release.validate_transaction(manifest_bytes,&journal,&metadata)
        .map_err(|_|Error::Journal)?;
    run_bound_with_inventory(store,bound,guid,active_kernel,retained_kernel,direction,
        manifest_bytes,release_metadata_raw,transaction_metadata_raw)
}

fn run_inner<S:Store>(store:&mut S,record:&BootRecord,guid:&str,active_kernel:&Contenido,
    retained_kernel:&Contenido,direction:Direction,metadata:Option<&NativeMetadata>)->Result<Journal,Error> {
    let (base,mut j)=preflight(store,record,guid,active_kernel,retained_kernel,direction,metadata)?;
    let mut adapter=Adapter{store,base,durable:j.clone(),touched:false,metadata};
    let result=(|| {
        match direction {
            Direction::Apply=>aplicador::aplicar(&mut j,&mut adapter),
            Direction::Revert=>aplicador::revertir(&mut j,&mut adapter),
        }.map_err(Error::Apply)?;
        let forward=direction==Direction::Apply;
        if j.estado!=(if forward {TxnState::Probando} else {TxnState::Revertido}) {return Err(Error::Journal);}
        for e in &j.entradas {
            let c=if forward {e.nuevo.as_ref()} else {e.respaldo.as_ref()};
            let ok=if let Some(m)=metadata {
                let meta=if forward {m.after(&e.path)} else {m.before(&e.path)};
                let actual=adapter.store.active_image(&e.path,image_bound(e)).map_err(|_|Error::Io)?;
                image_matches(actual.as_ref(),c,meta)
            } else {
                let c=c.ok_or(Error::Journal)?;
                let bytes=adapter.store.active(&e.path,in_memory(c)?).map_err(|_|Error::Io)?
                    .ok_or_else(||Error::Evidence(e.path.clone()))?;
                matches(&bytes,c)
            };
            if !ok {return Err(Error::Evidence(e.path.clone()));}
        }
        let release=adapter.store.active("etc/soso-release",4096).map_err(|_|Error::Io)?
            .ok_or_else(||Error::Evidence("etc/soso-release".into()))?;
        if !release_matches(record,&release,forward) {return Err(Error::Evidence("etc/soso-release".into()));}
        if adapter.durable!=j {return Err(Error::Journal);}
        Ok(j)
    })();
    if result.is_err() && adapter.touched {adapter.store.fence_uncertain();}
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::collections::BTreeMap;
    use crate::txn::{TxnId, journal::Entrada};
    const FILE:&str="bin/fixture";
    const RELEASE:&str="etc/soso-release";
    #[derive(Clone)]
    struct Mem {
        dirs:Vec<String>, history:BTreeMap<String,Vec<u8>>, active:BTreeMap<String,Vec<u8>>,
        metadata:BTreeMap<String,FileMetadata>,
        writes:usize, cut:Option<usize>, fenced:bool,
    }
    impl Mem {
        fn step(&mut self)->Result<(),()> {
            self.writes+=1;
            if self.cut==Some(self.writes) {Err(())} else {Ok(())}
        }
    }
    impl Reader for Mem {
        fn directories(&mut self)->Result<Vec<String>,history::HistoryError> {Ok(self.dirs.clone())}
        fn read(&mut self,path:&str,max:usize)->Result<Option<Vec<u8>>,history::HistoryError> {
            match self.history.get(path) {
                Some(b) if b.len()>max=>Err(history::HistoryError::Limit),
                b=>Ok(b.cloned()),
            }
        }
        fn measure(&mut self,path:&str,max:u64)->Result<Option<Contenido>,history::HistoryError> {
            Ok(self.read(path,max as usize)?.map(|b|content(&b)))
        }
    }
    impl Store for Mem {
        fn active(&mut self,path:&str,max:usize)->Result<Option<Vec<u8>>,()> {
            match self.active.get(path) {Some(b) if b.len()>max=>Err(()), b=>Ok(b.cloned())}
        }
        fn replace_existing(&mut self,path:&str,data:&[u8])->Result<(),()> {
            if self.fenced || !self.active.contains_key(path) {return Err(());}
            self.active.insert(path.into(),data.to_vec());self.step()
        }
        fn save_copy(&mut self,path:&str,data:&[u8])->Result<(),()> {
            if self.fenced {return Err(());}
            self.history.insert(path.into(),data.to_vec());self.step()
        }
        fn fence_uncertain(&mut self) {self.fenced=true;}
        fn active_image(&mut self,path:&str,max:u64)->Result<Option<FileImage>,()> {
            match (self.active.get(path),self.metadata.get(path)) {
                (Some(data),Some(metadata)) if data.len() as u64<=max=>
                    Ok(Some(FileImage{content:content(data),metadata:*metadata})),
                (None,None)=>Ok(None),
                _=>Err(()),
            }
        }
        fn publish_image(&mut self,path:&str,expected:Option<&FileImage>,
            target:Option<(&str,&FileImage)>)->Result<(),()> {
            if self.fenced || self.active_image(path,u64::MAX)?.as_ref()!=expected {return Err(());}
            match target {
                Some((from,image))=>{
                    let data=self.history.get(from).cloned().ok_or(())?;
                    if content(&data)!=image.content {return Err(());}
                    self.active.insert(path.into(),data);
                    self.metadata.insert(path.into(),image.metadata);
                }
                None=>{self.active.remove(path);self.metadata.remove(path);}
            }
            // One simulated durable publication, with the possible cut
            // after both bytes and metadata became visible.
            self.step()
        }
    }
    fn content(b:&[u8])->Contenido {Contenido{size:b.len() as u64,hash:crate::hex_sha256(b)}}
    fn fixture()->(Mem,BootRecord,Contenido,Contenido) {
        let id=TxnId::from_manifest(b"native root replacement");
        let base=format!("{}/{}",history::BASE,id.dir());
        let old=content(b"old kernel"); let new=content(b"new kernel");
        let mut j=Journal::nuevo(id,"1.1.0","1.0.0");
        j.estado=TxnState::Armado;j.seq=1;
        j.kernel_anterior=Some(old.clone());j.kernel_nuevo=Some(new.clone());
        let mut m=Mem{dirs:alloc::vec![id.dir()],history:BTreeMap::new(),active:BTreeMap::new(),
            metadata:BTreeMap::new(),writes:0,cut:None,fenced:false};
        for (path,before,after) in [(FILE,&b"old"[..],&b"new"[..]),
            (RELEASE,&b"version=1.0.0\n"[..],&b"version=1.1.0\n"[..])] {
            m.active.insert(path.into(),before.to_vec());
            m.history.insert(source(&base,De::Respaldo,path),before.to_vec());
            m.history.insert(source(&base,De::Preparado,path),after.to_vec());
            j.entradas.push(Entrada{accion:Accion::Reemplazar,progreso:Progreso::Respaldado,
                path:path.into(),nuevo:Some(content(after)),respaldo:Some(content(before))});
        }
        let mut entries=j.entradas.clone();
        for e in &mut entries {e.nuevo=None;}
        let point=Punto::nuevo(id,"1.0.0","fixture","esp",old.clone(),entries);
        m.history.insert(format!("{base}/punto.rec"),point.format());
        m.history.insert(format!("{base}/diario.1"),j.format());
        (m,BootRecord::nuevo(Decision::Armado,id,"1.1.0","1.0.0",1).con_punto(id),old,new)
    }
    fn metadata_fixture()->(Mem,BootRecord,Contenido,Contenido,NativeMetadata) {
        let (mut m,r,old,new)=fixture();
        let base=format!("{}/{}",history::BASE,r.dir);
        let mut j=select(&copies(&mut m,&base).unwrap()).unwrap();
        let original=FileMetadata{uid:7,gid:9,mode:0o751,mtime:10};
        let updated=FileMetadata{uid:0,gid:0,mode:0o644,mtime:20};
        let release=FileMetadata{uid:0,gid:0,mode:0o644,mtime:10};
        m.metadata=BTreeMap::from([(FILE.into(),original),(RELEASE.into(),release),
            ("lib/remove".into(),original)]);
        m.active.insert("lib/remove".into(),b"remove me".to_vec());
        m.history.insert(source(&base,De::Respaldo,"lib/remove"),b"remove me".to_vec());
        m.history.insert(source(&base,De::Preparado,"bin/add"),b"new file".to_vec());
        j.entradas.push(Entrada{accion:Accion::Crear,progreso:Progreso::Respaldado,
            path:"bin/add".into(),nuevo:Some(content(b"new file")),respaldo:None});
        j.entradas.push(Entrada{accion:Accion::Borrar,progreso:Progreso::Respaldado,
            path:"lib/remove".into(),nuevo:None,respaldo:Some(content(b"remove me"))});
        // Metadata-only change: identical contents must not be mistaken for
        // a completed mutation when uid, mode or mtime still differ.
        let path="lib/metadata-only";
        m.active.insert(path.into(),b"same".to_vec());
        m.metadata.insert(path.into(),original);
        for de in [De::Respaldo,De::Preparado] {
            m.history.insert(source(&base,de,path),b"same".to_vec());
        }
        j.entradas.push(Entrada{accion:Accion::Reemplazar,progreso:Progreso::Respaldado,
            path:path.into(),nuevo:Some(content(b"same")),respaldo:Some(content(b"same"))});
        let before=m.metadata.clone();
        let after=BTreeMap::from([(FILE.into(),updated),(RELEASE.into(),release),
            ("bin/add".into(),updated),(path.into(),updated)]);
        let meta=NativeMetadata::new(&j,before,after).unwrap();
        let mut entries=j.entradas.clone();
        for e in &mut entries {e.nuevo=None;}
        let point=Punto::nuevo(r.id,"1.0.0","fixture","esp",old.clone(),entries);
        m.history.insert(format!("{base}/punto.rec"),point.format());
        m.history.insert(format!("{base}/diario.1"),j.format());
        m.history.insert(format!("{base}/metadata.native.rec"),meta.format(&j).unwrap());
        (m,r,old,new,meta)
    }

    #[test]
    fn metadata_apply_and_revert_resume_after_each_publication() {
        let (initial,r,old,new,meta)=metadata_fixture();
        let mut applied=initial.clone();
        let j=run_with_metadata(&mut applied,&r,"esp",&new,&old,Direction::Apply,&meta).unwrap();
        assert_eq!(j.estado,TxnState::Probando);
        assert!(!applied.active.contains_key("lib/remove"));
        assert_eq!(applied.active.get("bin/add").unwrap(),b"new file");
        assert_eq!(applied.metadata.get("lib/metadata-only"),meta.after("lib/metadata-only"));
        for cut in 1..=applied.writes {
            let mut m=initial.clone();m.cut=Some(cut);
            assert!(run_with_metadata(&mut m,&r,"esp",&new,&old,Direction::Apply,&meta).is_err());
            assert!(m.fenced);m.fenced=false;m.cut=None;
            let base=format!("{}/{}",history::BASE,r.dir);
            if select(&copies(&mut m,&base).unwrap()).unwrap().estado!=TxnState::Probando {
                run_with_metadata(&mut m,&r,"esp",&new,&old,Direction::Apply,&meta).unwrap();
            }
            assert_eq!(m.active,applied.active,"apply cut {cut}");
            assert_eq!(m.metadata,applied.metadata,"apply cut {cut}");
        }
        let mut reverse=r.clone();reverse.decision=Decision::Revertir;reverse.seq+=1;
        applied.writes=0;
        let mut restored=applied.clone();
        assert_eq!(run_with_metadata(&mut restored,&reverse,"esp",&old,&old,Direction::Revert,&meta)
            .unwrap().estado,TxnState::Revertido);
        assert_eq!(restored.active,initial.active);
        assert_eq!(restored.metadata,initial.metadata);
        for cut in 1..=restored.writes {
            let mut m=applied.clone();m.cut=Some(cut);
            assert!(run_with_metadata(&mut m,&reverse,"esp",&old,&old,Direction::Revert,&meta).is_err());
            assert!(m.fenced);m.fenced=false;m.cut=None;
            let base=format!("{}/{}",history::BASE,r.dir);
            if select(&copies(&mut m,&base).unwrap()).unwrap().estado!=TxnState::Revertido {
                run_with_metadata(&mut m,&reverse,"esp",&old,&old,Direction::Revert,&meta).unwrap();
            }
            assert_eq!(m.active,initial.active,"revert cut {cut}");
            assert_eq!(m.metadata,initial.metadata,"revert cut {cut}");
        }
    }

    #[test]
    fn metadata_preflight_rejects_unexpected_state_before_mutation() {
        let (initial,r,old,new,meta)=metadata_fixture();
        let mut m=initial.clone();
        m.metadata.get_mut("lib/remove").unwrap().mode=0o777;
        assert!(run_with_metadata(&mut m,&r,"esp",&new,&old,Direction::Apply,&meta).is_err());
        assert_eq!(m.writes,0);
        let mut m=initial.clone();
        m.history.remove(&format!("{}/{}/metadata.native.rec",history::BASE,r.dir));
        assert!(run_with_metadata(&mut m,&r,"esp",&new,&old,Direction::Apply,&meta).is_err());
        assert_eq!(m.writes,0);
        let mut m=initial;
        assert_eq!(run(&mut m,&r,"esp",&new,&old,Direction::Apply),Err(Error::Unsupported));
        assert_eq!(m.writes,0);
    }

    #[test]
    fn bound_entry_rejects_untrusted_release_and_transaction_digests_before_mutation() {
        let (mut store,mut record,old,new,meta)=metadata_fixture();
        record.seq=2;
        record.elevar_suelo("1.0.0").unwrap();
        let raw=meta.format(&select(&copies(&mut store,
            &format!("{}/{}",history::BASE,record.id.dir())).unwrap()).unwrap()).unwrap();
        let bound=super::super::bootrec::BoundBootRecord::new(record.clone(),
            [0;32],crate::sha256(&raw)).unwrap();
        assert!(run_bound_with_release(&mut store,&bound,"esp",&new,&old,Direction::Apply,
            b"untrusted manifest",b"untrusted release metadata",&raw).is_err());
        assert_eq!(store.writes,0);
        let mut wrong=raw.clone();wrong[0]^=1;
        assert!(run_bound_with_release(&mut store,&bound,"esp",&new,&old,Direction::Apply,
            b"untrusted manifest",b"untrusted release metadata",&wrong).is_err());
        assert_eq!(store.writes,0);
    }

    #[test]
    fn legacy_applicator_refuses_sidecar_even_for_replacements() {
        let (mut m,r,old,new)=fixture();
        let base=format!("{}/{}",history::BASE,r.dir);
        let j=select(&copies(&mut m,&base).unwrap()).unwrap();
        let original=FileMetadata{uid:0,gid:0,mode:0o644,mtime:1};
        let updated=FileMetadata{mtime:2,..original};
        let before=BTreeMap::from([(FILE.into(),original),(RELEASE.into(),original)]);
        let after=BTreeMap::from([(FILE.into(),updated),(RELEASE.into(),updated)]);
        let meta=NativeMetadata::new(&j,before,after).unwrap();
        m.history.insert(format!("{base}/metadata.native.rec"),meta.format(&j).unwrap());
        assert_eq!(run(&mut m,&r,"esp",&new,&old,Direction::Apply),Err(Error::Unsupported));
        assert_eq!(m.writes,0);
    }

    #[test]
    fn preflight_rejects_bad_later_backup_before_any_write() {
        let (mut m,r,old,new)=fixture();
        let base=format!("{}/{}",history::BASE,r.dir);
        m.history.insert(source(&base,De::Respaldo,RELEASE),b"bad".to_vec());
        assert!(run(&mut m,&r,"esp",&new,&old,Direction::Apply).is_err());
        assert_eq!(m.writes,0); assert!(!m.fenced);
    }
    #[test]
    fn replacement_and_reversal_resume_after_every_durable_step() {
        let (initial,r,old,new)=fixture();
        let mut complete=initial.clone();
        assert_eq!(run(&mut complete,&r,"esp",&new,&old,Direction::Apply).unwrap().estado,TxnState::Probando);
        let steps=complete.writes;
        for cut in 1..=steps {
            let mut m=initial.clone();m.cut=Some(cut);
            assert!(run(&mut m,&r,"esp",&new,&old,Direction::Apply).is_err());
            assert!(m.fenced);
            // Drop volatile fault/fence as on a new boot. A durable final
            // state requires publication, not another application.
            m.fenced=false;m.cut=None;
            let base=format!("{}/{}",history::BASE,r.dir);
            if select(&copies(&mut m,&base).unwrap()).unwrap().estado!=TxnState::Probando {
                assert_eq!(run(&mut m,&r,"esp",&new,&old,Direction::Apply).unwrap().estado,TxnState::Probando);
            }
            assert_eq!(m.active,complete.active);
        }
        let mut reverse=r.clone(); reverse.decision=Decision::Revertir;
        reverse.seq+=1;
        complete.writes=0;
        let mut restored=complete.clone();
        assert_eq!(run(&mut restored,&reverse,"esp",&old,&old,Direction::Revert).unwrap().estado,TxnState::Revertido);
        assert_eq!(restored.active,initial.active);
        for cut in 1..=restored.writes {
            let mut m=complete.clone();m.cut=Some(cut);
            assert!(run(&mut m,&reverse,"esp",&old,&old,Direction::Revert).is_err());
            assert!(m.fenced);m.fenced=false;m.cut=None;
            let base=format!("{}/{}",history::BASE,r.dir);
            if select(&copies(&mut m,&base).unwrap()).unwrap().estado!=TxnState::Revertido {
                assert_eq!(run(&mut m,&reverse,"esp",&old,&old,Direction::Revert).unwrap().estado,TxnState::Revertido);
            }
            assert_eq!(m.active,initial.active);
        }
    }
    #[test]
    fn cannot_apply_with_previous_kernel_or_revert_without_explicit_decision() {
        let (mut m,r,old,new)=fixture();
        assert_eq!(run(&mut m,&r,"esp",&old,&old,Direction::Apply),Err(Error::Kernel));
        assert_eq!(run(&mut m,&r,"esp",&new,&old,Direction::Revert),Err(Error::Decision));
        assert_eq!(m.writes,0);
    }
}
