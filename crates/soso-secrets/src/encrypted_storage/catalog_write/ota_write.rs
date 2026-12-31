//! Internal offline A2 compare-and-publish primitive. Callers must
//! authenticate the inventory, operation directory and exclusive root
//! lease before invoking this code. Not a userspace or boot API.
//! Source content is copied from authenticated immutable extents in
//! the SAME old root. Never retain whole source files in plaintext RAM.
use super::*;
use soso_update_core::txn::{native_plan::FileImage,metadata::FileMetadata,journal::Medidor};

fn parent_path<'a>(items:&[Item],path:&'a str)->Result<(u64,&'a str),Error>{
    let relative=path.strip_prefix('/').ok_or(Error::InvalidContext)?;
    if relative.is_empty() || path.len()>super::super::read_view::MAX_PATH_BYTES{
        return Err(Error::InvalidContext);
    }
    let mut parts=relative.split('/').peekable();
    let mut parent=layout::ROOT_INODE;
    while let Some(part)=parts.next(){
        check_name(part)?;
        require_dir(items,parent)?;
        if parts.peek().is_none(){return Ok((parent,part));}
        let at=dirent_index(items,parent,part).ok_or(Error::InvalidContext)?;
        let Value::Dirent{child,..}=&items[at].value else{return Err(Error::Authentication);};
        parent=*child;
    }
    Err(Error::InvalidContext)
}

fn file_at(items:&[Item],parent:u64,name:&str)->Result<Option<(u64,FileMetadata,u64)>,Error>{
    let Some(at)=dirent_index(items,parent,name) else{return Ok(None);};
    let Value::Dirent{child,..}=&items[at].value else{return Err(Error::Authentication);};
    let Value::Inode{file_type:layout::FT_FILE,size,mtime,nlink:1,permissions}=
        &items[inode_index(items,*child)?].value else{return Err(Error::Authentication);};
    Ok(Some((*child,FileMetadata{uid:permissions.uid,gid:permissions.gid,
        mode:permissions.mode,mtime:*mtime},*size)))
}

/// Preparation may add the one operation subtree, and missing
/// ancestor directories on its path. Compare all remaining catalog
/// items, including non-managed files, exact extent references,
/// negative entries and inode permissions. Existing ancestor mtimes
/// are the only normalized metadata (directory insertion updates them).
#[cfg(feature="a2-confirmation")]
pub(in crate::encrypted_storage) fn verify_staging_scope(
    historical:&[Item],staged:&[Item],operation:&str)->Result<(),Error>{
    verify_application_scope(historical,staged,operation,core::iter::empty::<&str>())
}

/// Only images already authenticated against the exact release and
/// progress may be excluded from this comparison. An existing image
/// keeps its inode and dirent identity; a creation must have a fresh
/// inode and a deletion must have removed that inode entirely.
/// Everything else, including local files and directory metadata,
/// remains subject to the original staging comparison.
#[cfg(feature="a2-confirmation")]
pub(in crate::encrypted_storage) fn verify_application_scope<'p>(
    historical:&[Item],staged:&[Item],operation:&str,changed:impl IntoIterator<Item=&'p str>)
    ->Result<(),Error>{
    let mut old_inodes=BTreeSet::new();let mut new_inodes=BTreeSet::new();
    let mut old_keys=BTreeSet::new();let mut new_keys=BTreeSet::new();
    let mut paths=BTreeSet::new();
    for relative in changed{
        if !soso_update_core::es_inventario_nativo(relative) || !paths.insert(relative){
            return Err(Error::Authentication);
        }
        let path=alloc::format!("/{relative}");
        let (op,on)=parent_path(historical,&path)?;
        let (np,nn)=parent_path(staged,&path)?;
        if op!=np || on!=nn{return Err(Error::Authentication);}
        let old=file_at(historical,op,on)?;
        let new=file_at(staged,np,nn)?;
        let old_key=dirent_index(historical,op,on).map(|i|historical[i].key);
        let new_key=dirent_index(staged,np,nn).map(|i|staged[i].key);
        match (old,new){
            (Some((a,_,_)),Some((b,_,_)))=>{
                if a!=b || old_key!=new_key{return Err(Error::Authentication);}
            },
            (None,Some((b,_,_)))=>{
                if historical.binary_search_by_key(&Key::inode(b),|i|i.key).is_ok(){
                    return Err(Error::Authentication);
                }
            },
            (Some((a,_,_)),None)=>{
                if staged.binary_search_by_key(&Key::inode(a),|i|i.key).is_ok(){
                    return Err(Error::Authentication);
                }
            },
            (None,None)=>return Err(Error::Authentication),
        }
        if let Some((ino,_,_))=old{
            if !old_inodes.insert(ino){return Err(Error::Authentication);}
            old_keys.insert(old_key.ok_or(Error::Authentication)?);
        }
        if let Some((ino,_,_))=new{
            if !new_inodes.insert(ino){return Err(Error::Authentication);}
            new_keys.insert(new_key.ok_or(Error::Authentication)?);
        }
    }
    compare_staging_scope(historical,staged,operation,&old_inodes,&new_inodes,&old_keys,&new_keys)
}

#[cfg(feature="a2-confirmation")]
fn compare_staging_scope(historical:&[Item],staged:&[Item],operation:&str,
    old_images:&BTreeSet<u64>,new_images:&BTreeSet<u64>,
    old_image_keys:&BTreeSet<Key>,new_image_keys:&BTreeSet<Key>)->Result<(),Error>{
    check_name(operation)?;
    fn child(items:&[Item],parent:u64,name:&str)->Result<Option<(Key,u64)>,Error>{
        let Some(i)=dirent_index(items,parent,name) else{return Ok(None);};
        let item=&items[i];
        let Value::Dirent{child,..}=&item.value else{return Err(Error::Authentication);};
        require_dir(items,*child)?;
        Ok(Some((item.key,*child)))
    }
    let mut old_parent=Some(layout::ROOT_INODE);
    let mut parent=layout::ROOT_INODE;
    let mut normalized=BTreeSet::new();
    normalized.insert(parent);
    let mut omit_keys=BTreeSet::new();
    let mut new_dirs=BTreeSet::new();
    for name in ["var","lib","soso-update"]{
        let old=match old_parent{Some(p)=>child(historical,p,name)?,None=>None};
        let (key,ino)=child(staged,parent,name)?.ok_or(Error::Authentication)?;
        if let Some((old_key,old_ino))=old{
            if key!=old_key || ino!=old_ino{return Err(Error::Authentication);}
            old_parent=Some(old_ino);
            normalized.insert(ino);
        }else{
            // A new ancestor is only a root-owned, non-shared
            // directory, with no arbitrary sibling content.
            if historical.iter().any(|i|i.key.inode==ino){return Err(Error::Authentication);}
            let Value::Inode{file_type:layout::FT_DIR,nlink:1,permissions,..}=
                &staged[inode_index(staged,ino)?].value else{return Err(Error::Authentication);};
            if permissions.uid!=0 || permissions.gid!=0 || permissions.mode&0o022!=0{
                return Err(Error::Authentication);
            }
            omit_keys.insert(key);omit_keys.insert(Key::inode(ino));new_dirs.insert(ino);
            old_parent=None;
        }
        parent=ino;
    }
    if let Some(p)=old_parent{
        if dirent_index(historical,p,operation).is_some(){return Err(Error::Authentication);}
    }
    let (key,op)=child(staged,parent,operation)?.ok_or(Error::Authentication)?;
    omit_keys.insert(key);
    // Each directory/file in the new subtree must be a new, unaliased
    // inode. The authenticated graph has already checked reachability.
    let mut subtree=BTreeSet::new();let mut pending=alloc::vec![op];
    while let Some(ino)=pending.pop(){
        if !subtree.insert(ino) || new_dirs.contains(&ino) ||
            historical.binary_search_by_key(&Key::inode(ino),|i|i.key).is_ok(){
            return Err(Error::Authentication);
        }
        let Value::Inode{file_type,nlink:1,..}=&staged[inode_index(staged,ino)?].value
            else{return Err(Error::Authentication);};
        if !matches!(*file_type,layout::FT_DIR|layout::FT_FILE){return Err(Error::Authentication);}
        let start=staged.partition_point(|i|i.key.inode<ino);
        let end=staged.partition_point(|i|i.key.inode<=ino);
        for item in &staged[start..end]{
            match &item.value{
                Value::Dirent{child,..}=>{
                    pending.try_reserve(1).map_err(|_|Error::InvalidContext)?;
                    pending.push(*child);
                },
                Value::Inode{..}|Value::Extent(_)=>{},
                _=>return Err(Error::Authentication),
            }
        }
    }
    if subtree.iter().any(|ino|new_images.contains(ino)) ||
        new_dirs.iter().any(|ino|new_images.contains(ino)){
        return Err(Error::Authentication);
    }
    let mut actual=staged.iter().filter(|i|!subtree.contains(&i.key.inode) &&
        !omit_keys.contains(&i.key) && !new_images.contains(&i.key.inode) &&
        !new_image_keys.contains(&i.key));
    for old in historical.iter().filter(|i|!old_images.contains(&i.key.inode) &&
        !old_image_keys.contains(&i.key)){
        let item=actual.next().ok_or(Error::Authentication)?;
        if old.key!=item.key{return Err(Error::Authentication);}
        if normalized.contains(&old.key.inode) && old.key==Key::inode(old.key.inode){
            let mut value=item.value.clone();
            if let (Value::Inode{file_type:layout::FT_DIR,mtime,..},
                Value::Inode{file_type:layout::FT_DIR,mtime:previous,..})=(&mut value,&old.value){
                *mtime=*previous;
            }else{return Err(Error::Authentication);}
            if value!=old.value{return Err(Error::Authentication);}
        }else if item!=old{return Err(Error::Authentication);}
    }
    if actual.next().is_some(){return Err(Error::Authentication);}
    Ok(())
}

impl<D:BlockDevice> Storage<'_,D>{
    #[cfg(feature="a2-confirmation")]
    pub(in crate::encrypted_storage) fn ota_scope_items(&mut self,authority:&mut impl RootAuthority,
        key:&DataKey,max_slots:u64)->Result<Vec<Item>,Error>{
        let graph=self.write_base(authority,key,max_slots)?;
        let items=self.collect_catalog_items(&graph,key)?;
        self.check_catalog(authority,&graph,key)?;
        Ok(items)
    }

    fn ota_measure_inode(&mut self,authority:&mut impl RootAuthority,graph:&VerifiedGraph,
        key:&DataKey,ino:u64,size:u64)->Result<soso_update_core::txn::journal::Contenido,Error>{
        let mut meter=Medidor::default();
        let mut scratch=zeroize::Zeroizing::new([0;BLOCK_SIZE]);
        let mut offset=0;
        while offset<size{
            let n=(size-offset).min(BLOCK_SIZE as u64) as usize;
            if self.read_catalog_file(authority,graph,key,ino,offset,&mut scratch[..n])?!=n{
                return Err(Error::Authentication);
            }
            meter.tramo(&scratch[..n]);offset+=n as u64;
        }
        self.check_catalog(authority,graph,key)?;
        Ok(meter.fin())
    }

    /// Compare complete current image, then create/replace/delete the
    /// exact destination in one root CAS. The source must be a distinct
    /// unaliased regular file in this catalog, measured against the
    /// approved target. Sparse holes remain sparse; Relocate re-seals
    /// the authenticated source data for the destination inode. Directory
    /// metadata is preserved (the file journal does not authorize edits
    /// to parents). Missing parents, whiteouts and links are errors.
    pub(in crate::encrypted_storage) fn ota_publish_image(
        &mut self,authority:&mut impl RootAuthority,key:&DataKey,
        path:&str,expected:Option<&FileImage>,target:Option<(&str,&FileImage)>,
        max_slots:u64,min_remaining_physical:u64)->Result<RootPin,Error>{
        let result=(||{
            let graph=self.write_base(authority,key,max_slots)?;
            let mut items=self.collect_catalog_items(&graph,key)?;
            let mut next=graph.next_inode().ok_or(Error::Authentication)?;
            let (parent,name)=parent_path(&items,path)?;
            let current=file_at(&items,parent,name)?;
            match (current,expected){
                (None,None)=>{},
                (Some((ino,meta,size)),Some(image))=>{
                    if meta!=image.metadata || size!=image.content.size ||
                        self.ota_measure_inode(authority,&graph,key,ino,size)?!=image.content{
                        return Err(Error::Authentication);
                    }
                },
                _=>return Err(Error::Authentication),
            }
            let mut updates=Vec::new();
            if let Some((source,image))=target{
                if source==path || image.metadata.uid==u32::MAX ||
                    image.metadata.gid==u32::MAX || image.metadata.mode&!0o777!=0{
                    return Err(Error::InvalidContext);
                }
                let (sp,sn)=parent_path(&items,source)?;
                let (source_ino,_,size)=file_at(&items,sp,sn)?.ok_or(Error::Authentication)?;
                if current.is_some_and(|(ino,_,_)|ino==source_ino) ||
                    size!=image.content.size ||
                    self.ota_measure_inode(authority,&graph,key,source_ino,size)?!=image.content{
                    return Err(Error::Authentication);
                }
                if expected==Some(image){return Ok(self.active_pin);}
                let ino=if let Some((ino,_,_))=current{ino}else{
                    let ino=next;next=next.checked_add(1).ok_or(Error::InvalidContext)?;
                    let key=dirent_key(&items,parent,name)?;
                    items.try_reserve(2).map_err(|_|Error::InvalidContext)?;
                    items.push(Item{key,value:Value::Dirent{child:ino,name:name.as_bytes().to_vec()}});
                    ino
                };
                for item in &items{
                    if item.key.inode!=source_ino{continue;}
                    if let Value::Extent(extent)=&item.value{
                        let child=*graph.references().get(&extent.slot).ok_or(Error::Authentication)?;
                        if child.kind!=block::Kind::Data || child.owner!=source_ino ||
                            child.record.logical!=item.key.offset/BLOCK_SIZE as u64 ||
                            child.record.generation!=extent.generation || child.record.digest!=extent.digest{
                            return Err(Error::Authentication);
                        }
                        updates.try_reserve(1).map_err(|_|Error::InvalidContext)?;
                        updates.push(DataUpdate{key:Key{inode:ino,..item.key},input:DataInput::Relocate(child)});
                    }
                }
                items.retain(|i|!(i.key.inode==ino &&
                    matches!(&i.value,Value::Inode{..}|Value::Extent(_))));
                items.push(Item{key:Key::inode(ino),value:Value::Inode{
                    file_type:layout::FT_FILE,size,mtime:image.metadata.mtime,nlink:1,
                    permissions:layout::InodePermissions{uid:image.metadata.uid,
                        gid:image.metadata.gid,mode:image.metadata.mode}}});
            }else if let Some((ino,_,_))=current{
                let at=dirent_index(&items,parent,name).ok_or(Error::Authentication)?;
                items.remove(at);
                items.retain(|i|i.key.inode!=ino);
            }else{return Ok(self.active_pin);}
            self.commit_changes(authority,&graph,key,items,&updates,next,max_slots,
                min_remaining_physical,&BTreeSet::new())
        })();if result.is_err(){self.fenced=true;}result
    }
}


// The metadata-aware native A2 adapter is intentionally internal. The
// future privileged inventory coordinator must construct it only after
// durable application admission; it is not itself that admission.
use alloc::string::String;
use soso_update_core::txn::{TxnState,
    history::{self,Reader,HistoryError},journal::{Journal as A2Journal,Contenido},
    metadata::NativeMetadata,native_apply::Store};

struct ApplyStore<'s,'d,D,A>{
    storage:&'s mut Storage<'d,D>,
    root:&'s mut A,
    key:&'s DataKey,
    slots:u64,
    floor:u64,
    plan:A2Journal,
    metadata:NativeMetadata,
    base:String,
    fenced:bool,
}
impl<'s,'d,D:BlockDevice,A:RootAuthority> ApplyStore<'s,'d,D,A>{
    fn open(storage:&'s mut Storage<'d,D>,root:&'s mut A,key:&'s DataKey,
        slots:u64,floor:u64,plan:A2Journal,metadata:NativeMetadata)->Result<Self,Error>{
        plan.validate_native().map_err(|_|Error::Authentication)?;
        metadata.validate(&plan).map_err(|_|Error::Authentication)?;
        if plan.entradas.iter().any(|e|!soso_update_core::es_inventario_nativo(&e.path)){
            return Err(Error::Authentication);
        }
        let base=alloc::format!("{}/{}",history::BASE,plan.id.dir());
        storage.write_base(root,key,slots)?;
        Ok(Self{storage,root,key,slots,floor,plan,metadata,base,fenced:false})
    }
    fn check(&self)->Result<(),Error>{
        if self.fenced || self.storage.fenced{return Err(Error::Authentication);}
        Ok(())
    }
    fn read_file(&mut self,path:&str,max:usize)->Result<Option<Vec<u8>>,Error>{
        self.check()?;
        let graph=self.storage.write_base(self.root,self.key,self.slots)?;
        let items=self.storage.collect_catalog_items(&graph,self.key)?;
        let (parent,name)=parent_path(&items,path)?;
        let Some((ino,_,size))=file_at(&items,parent,name)? else{return Ok(None);};
        let size=usize::try_from(size).map_err(|_|Error::InvalidContext)?;
        if size>max{return Err(Error::InvalidContext);}
        let mut bytes=Vec::new();bytes.try_reserve_exact(size).map_err(|_|Error::InvalidContext)?;
        bytes.resize(size,0);
        for (i,chunk) in bytes.chunks_mut(BLOCK_SIZE).enumerate(){
            if self.storage.read_catalog_file(self.root,&graph,self.key,ino,
                (i as u64)*BLOCK_SIZE as u64,chunk)?!=chunk.len(){
                return Err(Error::Authentication);
            }
        }
        self.storage.check_catalog(self.root,&graph,self.key)?;
        Ok(Some(bytes))
    }
    fn image(&mut self,path:&str,max:u64)->Result<Option<FileImage>,Error>{
        self.check()?;
        let graph=self.storage.write_base(self.root,self.key,self.slots)?;
        let items=self.storage.collect_catalog_items(&graph,self.key)?;
        let (parent,name)=parent_path(&items,path)?;
        let Some((ino,metadata,size))=file_at(&items,parent,name)? else{return Ok(None);};
        if size>max{return Err(Error::InvalidContext);}
        let content=self.storage.ota_measure_inode(self.root,&graph,self.key,ino,size)?;
        Ok(Some(FileImage{content,metadata}))
    }
    fn entry(&self,path:&str)->Result<&soso_update_core::txn::journal::Entrada,()>{
        self.plan.entradas.iter().find(|e|e.path==path).ok_or(())
    }
    fn active_path(&self,path:&str)->Result<String,()>{
        if path!="etc/soso-release"{self.entry(path)?;}
        if !soso_update_core::txn::journal::ruta_nativa(path) ||
            !soso_update_core::es_inventario_nativo(path){return Err(());}
        Ok(alloc::format!("/{path}"))
    }
    fn history_path(&self,path:&str)->bool{
        let Some(rest)=path.strip_prefix(&self.base).and_then(|s|s.strip_prefix('/'))else{return false;};
        if matches!(rest,"diario.0"|"diario.1"|"punto.rec"|"metadata.native.rec"|
            "manifest.native.rec"|"metadata.release.rec"|"metadata.release.sha256"){return true;}
        if let Some(rel)=rest.strip_prefix("etapa/"){
            return self.entry(rel).is_ok_and(|e|e.nuevo.is_some());
        }
        if let Some(rel)=rest.strip_prefix("respaldo/"){
            return self.entry(rel).is_ok_and(|e|e.respaldo.is_some());
        }
        false
    }
    fn selected_journal(&mut self)->Result<(A2Journal,[Option<Vec<u8>>;2]),Error>{
        let a=self.read_file(&alloc::format!("{}/diario.0",self.base),history::MAX_RECORD)?;
        let b=self.read_file(&alloc::format!("{}/diario.1",self.base),history::MAX_RECORD)?;
        let j=A2Journal::pick_native([a.as_deref(),b.as_deref()]).map_err(|_|Error::Authentication)?;
        self.metadata.validate(&j).map_err(|_|Error::Authentication)?;
        // NativeMetadata binds immutable entries; also keep the exact
        // versions and both kernels from the admitted transaction.
        if j.id!=self.plan.id || j.version_anterior!=self.plan.version_anterior ||
            j.version_nueva!=self.plan.version_nueva || j.kernel_anterior!=self.plan.kernel_anterior ||
            j.kernel_nuevo!=self.plan.kernel_nuevo{
            return Err(Error::Authentication);
        }
        Ok((j,[a,b]))
    }
    fn journal_write(&mut self,path:&str,data:&[u8])->Result<(),Error>{
        self.journal_write_checked(path,data,false)
    }
    fn journal_write_checked(&mut self,path:&str,data:&[u8],confirm:bool)->Result<(),Error>{
        self.check()?;
        if data.len()>history::MAX_RECORD{return Err(Error::InvalidContext);}
        let next=A2Journal::parse(data).map_err(|_|Error::Authentication)?;
        let (old,copies)=self.selected_journal()?;
        self.metadata.validate(&next).map_err(|_|Error::Authentication)?;
        if path!=alloc::format!("{}/diario.{}",self.base,next.seq%2) ||
            next.prepare_native_advance([copies[0].as_deref(),copies[1].as_deref()])
                .map_err(|_|Error::Authentication)?.as_slice()!=data{
            return Err(Error::Authentication);
        }
        // Only forward application is admitted here. Reversal of an
        // encrypted root is a restore-as-new-generation operation.
        if if confirm{old.estado!=TxnState::Probando || next.estado!=TxnState::Confirmado}
            else{!matches!(next.estado,TxnState::Armado|TxnState::Aplicando|TxnState::Probando)}{
            return Err(Error::Authentication);
        }
        // Never publish progress ahead of the actual selected image,
        // even if a future adapter caller tries to skip the file CAS.
        // On transition to Probando remeasure every changed path.
        for (prior,entry) in old.entradas.iter().zip(&next.entradas){
            if !matches!(next.estado,TxnState::Probando|TxnState::Confirmado) && prior.progreso==entry.progreso{continue;}
            if entry.progreso!=soso_update_core::txn::journal::Progreso::Aplicado{
                return Err(Error::Authentication);
            }
            let expected=entry.nuevo.as_ref().zip(self.metadata.after(&entry.path))
                .map(|(content,metadata)|FileImage{content:content.clone(),metadata:*metadata});
            let bound=entry.nuevo.iter().chain(&entry.respaldo).map(|c|c.size).max().unwrap_or(0);
            let path=self.active_path(&entry.path).map_err(|_|Error::Authentication)?;
            if self.image(&path,bound)?!=expected{return Err(Error::Authentication);}
        }
        let graph=self.storage.write_base(self.root,self.key,self.slots)?;
        let mut items=self.storage.collect_catalog_items(&graph,self.key)?;
        let mut next_inode=graph.next_inode().ok_or(Error::Authentication)?;
        let (parent,name)=parent_path(&items,path)?;
        let (ino,permissions,mtime)=if let Some((ino,meta,_))=file_at(&items,parent,name)?{
            (ino,layout::InodePermissions{uid:meta.uid,gid:meta.gid,mode:meta.mode},meta.mtime)
        }else{
            let ino=next_inode;next_inode=ino.checked_add(1).ok_or(Error::InvalidContext)?;
            let key=dirent_key(&items,parent,name)?;
            items.try_reserve(2).map_err(|_|Error::InvalidContext)?;
            items.push(Item{key,value:Value::Dirent{child:ino,name:name.as_bytes().to_vec()}});
            (ino,layout::InodePermissions{uid:0,gid:0,mode:0o600},0)
        };
        items.retain(|i|!(i.key.inode==ino && matches!(&i.value,Value::Inode{..}|Value::Extent(_))));
        items.push(Item{key:Key::inode(ino),value:Value::Inode{file_type:layout::FT_FILE,
            size:data.len() as u64,mtime,nlink:1,permissions}});
        self.storage.commit_catalog_file(self.root,&graph,self.key,items,ino,data,next_inode,
            self.slots,self.floor)?;
        let (selected,actual)=self.selected_journal()?;
        if selected!=next || actual[(next.seq%2) as usize].as_deref()!=Some(data) ||
            actual[(1-next.seq%2) as usize]!=copies[(1-next.seq%2) as usize]{
            return Err(Error::Authentication);
        }
        Ok(())
    }
}
impl<D:BlockDevice,A:RootAuthority> Reader for ApplyStore<'_,'_,D,A>{
    fn directories(&mut self)->Result<Vec<String>,HistoryError>{
        self.check().map_err(|_|HistoryError::Io)?;
        let graph=self.storage.write_base(self.root,self.key,self.slots).map_err(|_|HistoryError::Io)?;
        let items=self.storage.collect_catalog_items(&graph,self.key).map_err(|_|HistoryError::Io)?;
        let (parent,name)=parent_path(&items,history::BASE).map_err(|_|HistoryError::Directory)?;
        let index=dirent_index(&items,parent,name).ok_or(HistoryError::Directory)?;
        let Value::Dirent{child,..}=&items[index].value else{return Err(HistoryError::Directory);};
        require_dir(&items,*child).map_err(|_|HistoryError::Directory)?;
        let mut out=Vec::new();
        for item in &items{
            if item.key.inode!=*child{continue;}
            match &item.value{
                Value::Dirent{child,name}=>{
                    require_dir(&items,*child).map_err(|_|HistoryError::Directory)?;
                    let name=core::str::from_utf8(name).map_err(|_|HistoryError::Directory)?;
                    out.try_reserve(1).map_err(|_|HistoryError::Limit)?;
                    out.push(String::from(name));
                },
                Value::Whiteout{..}=>return Err(HistoryError::Directory),
                _=>{},
            }
        }
        self.storage.check_catalog(self.root,&graph,self.key).map_err(|_|HistoryError::Io)?;
        Ok(out)
    }
    fn read(&mut self,path:&str,max:usize)->Result<Option<Vec<u8>>,HistoryError>{
        if !self.history_path(path){return Err(HistoryError::Directory);}
        self.read_file(path,max).map_err(|_|HistoryError::Io)
    }
    fn measure(&mut self,path:&str,max:u64)->Result<Option<Contenido>,HistoryError>{
        if !self.history_path(path){return Err(HistoryError::Directory);}
        Ok(self.image(path,max).map_err(|_|HistoryError::Io)?.map(|i|i.content))
    }
}
impl<D:BlockDevice,A:RootAuthority> Store for ApplyStore<'_,'_,D,A>{
    fn active(&mut self,path:&str,max:usize)->Result<Option<Vec<u8>>,()>{
        let path=self.active_path(path)?;
        self.read_file(&path,max).map_err(|_|())
    }
    fn active_image(&mut self,path:&str,max:u64)->Result<Option<FileImage>,()>{
        let path=self.active_path(path)?;
        self.image(&path,max).map_err(|_|())
    }
    fn replace_existing(&mut self,_:&str,_:&[u8])->Result<(),()>{Err(())}
    fn save_copy(&mut self,path:&str,data:&[u8])->Result<(),()>{
        let result=self.journal_write(path,data).map_err(|_|());
        if result.is_err(){self.fence_uncertain();}
        result
    }
    fn fence_uncertain(&mut self){self.fenced=true;self.storage.fenced=true;}
    fn publish_image(&mut self,path:&str,expected:Option<&FileImage>,
        target:Option<(&str,&FileImage)>)->Result<(),()>{
        let result=(||{
            self.check().map_err(|_|())?;
            let active=self.active_path(path)?;
            let (j,_)=self.selected_journal().map_err(|_|())?;
            if j.estado!=TxnState::Aplicando{return Err(());}
            let entry=j.entradas.iter().find(|e|e.path==path).ok_or(())?;
            if entry.progreso!=soso_update_core::txn::journal::Progreso::Respaldado{return Err(());}
            let before=entry.respaldo.as_ref().zip(self.metadata.before(path))
                .map(|(c,m)|FileImage{content:c.clone(),metadata:*m});
            let after=entry.nuevo.as_ref().zip(self.metadata.after(path))
                .map(|(c,m)|FileImage{content:c.clone(),metadata:*m});
            if expected!=before.as_ref() && expected!=after.as_ref(){return Err(());}
            match (target,after.as_ref()){
                (Some((from,image)),Some(want)) if image==want &&
                    from==alloc::format!("{}/etapa/{path}",self.base)=>{},
                (None,None)=>{},
                _=>return Err(()),
            }
            self.storage.ota_publish_image(self.root,self.key,&active,expected,target,self.slots,self.floor)
                .map_err(|_|())?;
            Ok(())
        })();if result.is_err(){self.fence_uncertain();}result
    }
}

impl<D:BlockDevice> Storage<'_,D>{
    /// Only the offline inventory coordinator may call this entry after
    /// checking selected preparation, actual progress and kernel bytes.
    /// No public userspace or boot dispatch; keep the raw adapter private.
    #[cfg(feature="a2-confirmation")]
    pub(in crate::encrypted_storage) fn ota_apply_bound<A:RootAuthority>(
        &mut self,root:&mut A,key:&DataKey,slots:u64,floor:u64,
        plan:A2Journal,bound:&soso_update_core::txn::bootrec::BoundBootRecord,guid:&str,
        installed:&Contenido,retained:&Contenido)->Result<A2Journal,Error>{
        use soso_update_core::txn::native_apply::{self,NATIVE_MANIFEST_NAME,
            NATIVE_RELEASE_METADATA_NAME,NATIVE_TRANSACTION_METADATA_NAME};
        let result=(||{
            let identity=sosofs::permissions::Identity{uid:0,gid:0,groups:&[]};
            let (manifest,release,raw)={
                let mut view=super::super::read_view::ReadView::open(self,root,key,identity,1,slots)
                    .map_err(|_|Error::Authentication)?;
                let base=alloc::format!("{}/{}",history::BASE,plan.id.dir());
                let mut read=|name:&str|view.ota_record(&alloc::format!("{base}/{name}"),history::MAX_RECORD)
                    .map_err(|_|Error::Authentication)?.ok_or(Error::Authentication);
                (read(NATIVE_MANIFEST_NAME)?,read(NATIVE_RELEASE_METADATA_NAME)?,
                    read(NATIVE_TRANSACTION_METADATA_NAME)?)
            };
            let metadata=bound.verify_inventory(&plan,&raw).map_err(|_|Error::Authentication)?;
            let mut adapter=ApplyStore::open(self,root,key,slots,floor,plan.clone(),metadata)?;
            if adapter.selected_journal()?.0!=plan{return Err(Error::Authentication);}
            native_apply::run_bound_with_release(&mut adapter,bound,guid,installed,retained,
                native_apply::Direction::Apply,&manifest,&release,&raw)
                .map_err(|_|Error::Authentication)
        })();if result.is_err(){self.fenced=true;}result
    }

    /// Only the inventory health coordinator may call this restricted
    /// terminal step. The general apply adapter remains unable to
    /// publish Confirmado. Preserve the alternating predecessor copy.
    #[cfg(feature="a2-confirmation")]
    pub(in crate::encrypted_storage) fn ota_confirm_health<A:RootAuthority>(
        &mut self,root:&mut A,key:&DataKey,slots:u64,floor:u64,
        plan:A2Journal,bound:&soso_update_core::txn::bootrec::BoundBootRecord,
        expected_trial:[u8;32])->Result<A2Journal,Error>{
        let result=(||{
            if plan.estado!=TxnState::Probando ||
                crate::digest(&plan.format())!=expected_trial ||
                bound.decision().decision!=soso_update_core::txn::bootrec::Decision::Probando{
                return Err(Error::Authentication);
            }
            let identity=sosofs::permissions::Identity{uid:0,gid:0,groups:&[]};
            let raw={
                let mut view=super::super::read_view::ReadView::open(self,root,key,identity,1,slots)
                    .map_err(|_|Error::Authentication)?;
                let path=alloc::format!("{}/{}/{}",history::BASE,plan.id.dir(),
                    soso_update_core::txn::native_apply::NATIVE_TRANSACTION_METADATA_NAME);
                view.ota_record(&path,history::MAX_RECORD).map_err(|_|Error::Authentication)?
                    .ok_or(Error::Authentication)?
            };
            let metadata=bound.verify_inventory(&plan,&raw).map_err(|_|Error::Authentication)?;
            let mut adapter=ApplyStore::open(self,root,key,slots,floor,plan.clone(),metadata)?;
            let (actual,copies)=adapter.selected_journal()?;
            if actual!=plan{return Err(Error::Authentication);}
            let mut next=plan;
            next.avanzar(soso_update_core::txn::TxnEvent::PruebaSuperada).map_err(|_|Error::Authentication)?;
            let bytes=next.prepare_native_advance([copies[0].as_deref(),copies[1].as_deref()])
                .map_err(|_|Error::Authentication)?;
            let path=alloc::format!("{}/diario.{}",adapter.base,next.seq%2);
            adapter.journal_write_checked(&path,&bytes,true)?;
            Ok(next)
        })();if result.is_err(){self.fenced=true;}result
    }

    // Test-only adapter entry without firmware or inventory admission.
    // It must never be used by the privileged coordinator.
    // Intentionally test-only until the privileged coordinator can
    // bind staged root and immutable plan to the selected inventory
    // and recover the authorization across root CAS publications.
    #[cfg(test)]
    pub(in crate::encrypted_storage) fn ota_apply_fixture<A:RootAuthority>(
        &mut self,root:&mut A,key:&DataKey,slots:u64,floor:u64,
        plan:A2Journal,metadata:NativeMetadata,
        decision:&soso_update_core::txn::bootrec::BootRecord,guid:&str,
        installed:&Contenido,retained:&Contenido)->Result<A2Journal,Error>{
        let mut adapter=ApplyStore::open(self,root,key,slots,floor,plan,metadata.clone())?;
        soso_update_core::txn::native_apply::run_with_metadata(&mut adapter,decision,guid,
            installed,retained,soso_update_core::txn::native_apply::Direction::Apply,&metadata)
            .map_err(|_|Error::Authentication)
    }
}
