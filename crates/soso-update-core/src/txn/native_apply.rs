//! Native root-only application/reversal. Deliberately admits only
//! replacement of existing regular files: legacy inventories do not encode
//! ownership, modes or ACLs needed to recreate deleted files safely.
//! The caller holds exclusive root ownership and independently verifies
//! the actual running and retained EFI kernel. No ESP writes here.
use alloc::{format, string::String, vec::Vec};
use super::{
    aplicador::{self, De, Sistema, Fallo},
    bootrec::{BootRecord, Decision}, history::{self, Reader},
    journal::{Accion, Contenido, Journal, Progreso}, punto::Punto,
    reconcile::{reconcile, EstadoEsp, EstadoJournal, Recuperacion}, TxnState,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction { Apply, Revert }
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
}
fn matches(data:&[u8], c:&Contenido)->bool {
    data.len() as u64==c.size && crate::hex_sha256(data)==c.hash
}
fn bounded(c:&Contenido)->Result<usize,Error> {
    if c.size>history::MAX_BACKUP as u64 {return Err(Error::Limit);}
    Ok(c.size as usize)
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
    active_kernel:&Contenido,retained_kernel:&Contenido,dir:Direction)
    ->Result<(String,Journal),Error>
{
    if record.dir!=record.id.dir() || record.punto!=Some(record.id)
        || record.seq.checked_add(2).is_none_or(|n|n==u64::MAX)
        || !record.permite_version(&record.version_anterior)
        || !record.permite_version(&record.version_nueva) {
        return Err(Error::Decision);
    }
    let dirs=store.directories().map_err(|_|Error::Io)?;
    if dirs.len()!=1 || dirs[0]!=record.dir {return Err(Error::Unsupported);}
    let base=format!("{}/{}",history::BASE,record.dir);
    let j=select(&copies(store,&base)?)?;
    if j.id!=record.id || j.version_nueva!=record.version_nueva
        || j.version_anterior!=record.version_anterior {
        return Err(Error::Journal);
    }
    let action=reconcile(&EstadoEsp::Registro(record.clone()),&EstadoJournal::Diario(j.clone()));
    let allowed=match dir {
        Direction::Apply=>record.decision==Decision::Armado && action==Recuperacion::Aplicar(j.id),
        Direction::Revert=>record.decision==Decision::Revertir && action==Recuperacion::Revertir(j.id)
            && j.estado!=TxnState::Armado,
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
    if j.entradas.is_empty() || j.entradas.len()>16384 || j.format().len()>history::MAX_RECORD {
        return Err(Error::Limit);
    }
    let mut total=0u64;
    let mut has_release=false;
    for e in &j.entradas {
        // Reserved marker is not a managed root file, even in a test.
        if e.accion!=Accion::Reemplazar || e.path==super::native_publish::guest_fixture::ROOT_MARKER {
            return Err(Error::Unsupported);
        }
        let old=e.respaldo.as_ref().ok_or(Error::Journal)?;
        let new=e.nuevo.as_ref().ok_or(Error::Journal)?;
        for c in [old,new] {
            total=total.checked_add(c.size).ok_or(Error::Limit)?;
            if total>256*1024*1024 {return Err(Error::Limit);}
            bounded(c)?;
        }
        let before=store.read(&source(&base,De::Respaldo,&e.path),bounded(old)?)
            .map_err(|_|Error::Io)?.ok_or_else(||Error::Evidence(e.path.clone()))?;
        let after=store.read(&source(&base,De::Preparado,&e.path),bounded(new)?)
            .map_err(|_|Error::Io)?.ok_or_else(||Error::Evidence(e.path.clone()))?;
        if !matches(&before,old) || !matches(&after,new) {return Err(Error::Evidence(e.path.clone()));}
        if e.path=="etc/soso-release" {
            has_release=true;
            if before.len()>4096 || after.len()>4096
                || !release_matches(record,&before,false) || !release_matches(record,&after,true) {
                return Err(Error::Evidence(e.path.clone()));
            }
        }
        drop(before);
        drop(after);
        let active=store.active(&e.path,bounded(old)?.max(bounded(new)?))
            .map_err(|_|Error::Io)?.ok_or_else(||Error::Evidence(e.path.clone()))?;
        let old_ok=matches(&active,old);
        let new_ok=matches(&active,new);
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

struct Adapter<'a,S> { store:&'a mut S, base:String, durable:Journal, touched:bool }
impl<S:Store> Sistema for Adapter<'_,S> {
    fn leer(&mut self,de:De,path:&str)->Option<Vec<u8>> {
        let e=self.durable.entradas.iter().find(|e|e.path==path)?;
        let c=match de {De::Preparado=>e.nuevo.as_ref()?,De::Respaldo=>e.respaldo.as_ref()?};
        self.store.read(&source(&self.base,de,path),bounded(c).ok()?).ok().flatten()
    }
    fn escribir(&mut self,path:&str,data:&[u8])->Result<(),()> {
        let e=self.durable.entradas.iter().find(|e|e.path==path).ok_or(())?;
        let old=e.respaldo.as_ref().ok_or(())?;
        let new=e.nuevo.as_ref().ok_or(())?;
        let want=if self.durable.estado==TxnState::Revirtiendo {old} else if self.durable.estado==TxnState::Aplicando {new} else {return Err(());};
        if !matches(data,want) {return Err(());}
        let current=self.store.active(path,bounded(old).map_err(|_|())?.max(bounded(new).map_err(|_|())?))?.ok_or(())?;
        if matches(&current,want) {return Ok(());}
        if !matches(&current,old) && !matches(&current,new) {return Err(());}
        self.touched=true;
        self.store.replace_existing(path,data)?;
        let actual=self.store.active(path,data.len())?.ok_or(())?;
        if actual!=data {return Err(());}
        Ok(())
    }
    fn borrar(&mut self,_:&str)->Result<(),()> {Err(())}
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
    let (base,mut j)=preflight(store,record,guid,active_kernel,retained_kernel,direction)?;
    let mut adapter=Adapter{store,base,durable:j.clone(),touched:false};
    let result=(|| {
        match direction {
            Direction::Apply=>aplicador::aplicar(&mut j,&mut adapter),
            Direction::Revert=>aplicador::revertir(&mut j,&mut adapter),
        }.map_err(Error::Apply)?;
        let forward=direction==Direction::Apply;
        if j.estado!=(if forward {TxnState::Probando} else {TxnState::Revertido}) {return Err(Error::Journal);}
        for e in &j.entradas {
            let c=if forward {e.nuevo.as_ref()} else {e.respaldo.as_ref()}.ok_or(Error::Journal)?;
            let bytes=adapter.store.active(&e.path,bounded(c)?).map_err(|_|Error::Io)?
                .ok_or_else(||Error::Evidence(e.path.clone()))?;
            if !matches(&bytes,c) {return Err(Error::Evidence(e.path.clone()));}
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
            writes:0,cut:None,fenced:false};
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
