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

impl<D:BlockDevice> Storage<'_,D>{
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
