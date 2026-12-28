//! Offline writable upper layer over one independently verified lower
//! scope. Materialize missing merge-directory ancestors transactionally.
//! All name/data/whiteout changes publish in one upper root CAS;
//! the lower is borrowed read-only for the complete exclusive lease.
//! No syscall, multi-writer, recursive directory copy-up or cross-mount rename.
use super::*;
use crate::encrypted_storage::read_view::{ReadView,ViewError,MAX_PATH_BYTES,MAX_COMPONENTS,MAX_READ_BYTES};
use sosofs::permissions::{self,Access,Identity};
use alloc::string::String;

fn map_view(e:ViewError)->Error{
    match e{ViewError::Storage(e)=>e,ViewError::Denied=>Error::Authentication,
        _=>Error::InvalidContext}
}
fn metadata(items:&[Item],ino:u64)->Result<(u8,layout::InodePermissions),Error>{
    match &items[inode_index(items,ino)?].value{
        Value::Inode{file_type,permissions,..}=>Ok((*file_type,*permissions)),
        _=>Err(Error::InvalidEnvelope),
    }
}
fn parent<'a>(items:&[Item],scope:u64,path:&'a str,id:Identity<'_>)
    ->Result<(u64,&'a str,layout::InodePermissions),Error>
{
    if path.len()>MAX_PATH_BYTES || !path.starts_with('/') || path=="/"{
        return Err(Error::InvalidContext);
    }
    let mut parts=path[1..].split('/').peekable();
    let mut ino=scope;
    let mut count=0;
    while let Some(name)=parts.next(){
        count+=1;
        if count>MAX_COMPONENTS{return Err(Error::InvalidContext);}
        check_name(name)?;
        let (kind,p)=metadata(items,ino)?;
        if kind!=layout::FT_DIR || !permissions::permits(id,p,Access::SEARCH){
            return Err(Error::Authentication);
        }
        if parts.peek().is_none(){
            if !permissions::permits(id,p,Access::CHANGE_DIRECTORY){
                return Err(Error::Authentication);
            }
            return Ok((ino,name,p));
        }
        let index=dirent_index(items,ino,name).ok_or(Error::InvalidContext)?;
        let Value::Dirent{child,..}=&items[index].value else{return Err(Error::InvalidContext);};
        ino=*child;
    }
    Err(Error::InvalidContext)
}
/// Walk upper ancestors, materializing only directories that are visible
/// in the lower. All new nodes remain in the in-memory candidate until
/// the enclosing operation publishes. Never consume a whiteout during
/// implicit parent creation. Preserve ordinary ownership and mode.
fn is_opaque(items:&[Item],ino:u64)->bool{
    items.binary_search_by_key(&encrypted_catalog::opaque_key(ino),|i|i.key)
        .is_ok_and(|i|matches!(&items[i].value,Value::OpaqueDirectory))
}

fn mark_opaque(items:&mut Vec<Item>,ino:u64)->Result<(),Error>{
    let key=encrypted_catalog::opaque_key(ino);
    match items.binary_search_by_key(&key,|i|i.key){
        Ok(i) if matches!(&items[i].value,Value::OpaqueDirectory)=>Ok(()),
        Ok(_)=>Err(Error::InvalidContext),
        Err(i)=>{
            items.try_reserve(1).map_err(|_|Error::InvalidContext)?;
            items.insert(i,Item{key,value:Value::OpaqueDirectory});
            Ok(())
        },
    }
}

fn materialize_parent<'a,D:BlockDevice,A:RootAuthority>(
    items:&mut Vec<Item>,next:&mut u64,scope:u64,path:&'a str,
    id:Identity<'_>,lower:&mut ReadView<'_,'_,'_,D,A>,mtime:u64
)->Result<(u64,&'a str,layout::InodePermissions,bool),Error>{
    if path.len()>MAX_PATH_BYTES || !path.starts_with('/') || path=="/"{
        return Err(Error::InvalidContext);
    }
    let mut parts=path[1..].split('/').peekable();
    let mut ino=scope;
    let mut prefix=String::new();
    let mut lower_visible=true;
    let mut count=0;
    while let Some(name)=parts.next(){
        count+=1;
        if count>MAX_COMPONENTS{return Err(Error::InvalidContext);}
        check_name(name)?;
        let (kind,p)=metadata(items,ino)?;
        if kind!=layout::FT_DIR || !permissions::permits(id,p,Access::SEARCH){
            return Err(Error::Authentication);
        }
        if is_opaque(items,ino){lower_visible=false;}
        if parts.peek().is_none(){
            if !permissions::permits(id,p,Access::CHANGE_DIRECTORY){
                return Err(Error::Authentication);
            }
            return Ok((ino,name,p,lower_visible));
        }
        prefix.push('/');prefix.push_str(name);
        if let Some(index)=dirent_index(items,ino,name){
            let Value::Dirent{child,..}=&items[index].value else{return Err(Error::InvalidContext);};
            ino=*child;
            continue;
        }
        if !permissions::permits(id,p,Access::CHANGE_DIRECTORY){
            return Err(Error::Authentication);
        }
        if !lower_visible{return Err(Error::InvalidContext);}
        let stat=lower.stat(&prefix).map_err(map_view)?;
        if stat.file_type!=layout::FT_DIR || stat.permissions.mode & !0o1777!=0
            || !permissions::permits(id,stat.permissions,Access::SEARCH)
        {return Err(Error::Authentication);}
        let child=*next;
        *next=next.checked_add(1).ok_or(Error::InvalidContext)?;
        let key=dirent_key(items,ino,name)?;
        items.try_reserve(2).map_err(|_|Error::InvalidContext)?;
        touch_dir(items,ino,mtime)?;
        items.push(Item{key,value:Value::Dirent{child,name:name.as_bytes().to_vec()}});
        items.push(Item{key:Key::inode(child),value:Value::Inode{file_type:layout::FT_DIR,
            size:0,mtime:stat.mtime,nlink:1,permissions:stat.permissions}});
        items.sort_by_key(|i|i.key);
        ino=child;
    }
    Err(Error::InvalidContext)
}

fn no_lower_destination<D:BlockDevice,A:RootAuthority>(
    lower:&mut ReadView<'_,'_,'_,D,A>,path:&str)->Result<(),Error>
{
    match lower.stat(path){
        Err(ViewError::NotFound|ViewError::Whiteout)=>Ok(()),
        Ok(_)=>Err(Error::InvalidContext),
        Err(e)=>Err(map_view(e)),
    }
}
fn remove_regular(items:&mut Vec<Item>,index:usize)->Result<u64,Error>{
    let Value::Dirent{child,..}=&items[index].value else{return Err(Error::InvalidContext);};
    let ino=*child;
    let n=inode_index(items,ino)?;
    let Value::Inode{file_type,nlink,..}=&mut items[n].value else{return Err(Error::InvalidEnvelope);};
    if *file_type!=layout::FT_FILE || *nlink==0{return Err(Error::InvalidContext);}
    let links=*nlink;
    if links>1{*nlink-=1;}
    // caller replaces the dirent with whiteout first, or uses its key
    // to find the marker again after deletion. Inode IDs never reused.
    items.remove(index);
    if links==1{items.retain(|i|i.key.inode!=ino);}
    Ok(ino)
}

impl<D:BlockDevice> Storage<'_,D>{
    /// Materialize a visible lower directory and missing ancestors.
    /// This is a merge directory, not an opaque or recursive copy:
    /// untouched children remain visible through the read-only lower.
    pub fn overlay_materialize_directory<LD:BlockDevice,LA:RootAuthority>(
        &mut self,authority:&mut impl RootAuthority,key:&DataKey,
        lower:&mut ReadView<'_,'_,'_,LD,LA>,identity:Identity<'_>,upper_scope:u64,
        path:&str,mtime:u64,max_slots:u64,min_remaining_physical:u64)
        ->Result<(u64,RootPin),Error>
    {
        let result=(||{
            lower.check_overlay_source(identity,self.active_pin).map_err(map_view)?;
            let graph=self.write_base(authority,key,max_slots)?;
            let mut items=self.collect_catalog_items(&graph,key)?;
            let mut next=graph.next_inode().ok_or(Error::Authentication)?;
            let (parent,name,_,visible)=materialize_parent(&mut items,&mut next,upper_scope,path,identity,lower,mtime)?;
            if dirent_index(&items,parent,name).is_some(){return Err(Error::InvalidContext);}
            if !visible{return Err(Error::InvalidContext);}
            let stat=lower.stat(path).map_err(map_view)?;
            if stat.file_type!=layout::FT_DIR || stat.permissions.mode & !0o1777!=0
                || !permissions::permits(identity,stat.permissions,Access::SEARCH){
                return Err(Error::Authentication);
            }
            let ino=next;
            next=next.checked_add(1).ok_or(Error::InvalidContext)?;
            let entry=dirent_key(&items,parent,name)?;
            items.try_reserve(2).map_err(|_|Error::InvalidContext)?;
            touch_dir(&mut items,parent,mtime)?;
            items.push(Item{key:entry,value:Value::Dirent{child:ino,name:name.as_bytes().to_vec()}});
            items.push(Item{key:Key::inode(ino),value:Value::Inode{file_type:layout::FT_DIR,
                size:0,mtime:stat.mtime,nlink:1,permissions:stat.permissions}});
            lower.check_overlay_source(identity,self.active_pin).map_err(map_view)?;
            let pin=self.commit_catalog_file(authority,&graph,key,items,ino,&[],next,max_slots,min_remaining_physical)?;
            lower.check_overlay_source(identity,pin).map_err(map_view)?;
            Ok((ino,pin))
        })();
        if result.is_err(){self.fenced=true;}
        result
    }

    /// Create a new opaque directory. A whiteout can be consumed only
    /// together with the opacity barrier, never resurrecting children.
    pub fn overlay_mkdir<LD:BlockDevice,LA:RootAuthority>(
        &mut self,authority:&mut impl RootAuthority,key:&DataKey,
        lower:&mut ReadView<'_,'_,'_,LD,LA>,identity:Identity<'_>,upper_scope:u64,
        path:&str,mode:u16,umask:u16,mtime:u64,max_slots:u64,min_remaining_physical:u64)
        ->Result<(u64,RootPin),Error>
    {
        let result=(||{
            lower.check_overlay_source(identity,self.active_pin).map_err(map_view)?;
            let graph=self.write_base(authority,key,max_slots)?;
            let mut items=self.collect_catalog_items(&graph,key)?;
            let mut next=graph.next_inode().ok_or(Error::Authentication)?;
            let (parent,name,p,visible)=materialize_parent(&mut items,&mut next,upper_scope,path,identity,lower,mtime)?;
            let permissions=permissions::creation_permissions(identity,p,mode,umask,true)
                .ok_or(Error::Authentication)?;
            if visible && dirent_index(&items,parent,name).is_none(){no_lower_destination(lower,path)?;}
            let entry=create_dirent_key(&mut items,parent,name)?;
            let ino=next;
            next=next.checked_add(1).ok_or(Error::InvalidContext)?;
            items.try_reserve(2).map_err(|_|Error::InvalidContext)?;
            touch_dir(&mut items,parent,mtime)?;
            items.push(Item{key:entry,value:Value::Dirent{child:ino,name:name.as_bytes().to_vec()}});
            items.push(Item{key:Key::inode(ino),value:Value::Inode{file_type:layout::FT_DIR,
                size:0,mtime,nlink:1,permissions}});
            items.sort_by_key(|i|i.key);
            mark_opaque(&mut items,ino)?;
            lower.check_overlay_source(identity,self.active_pin).map_err(map_view)?;
            let pin=self.commit_catalog_file(authority,&graph,key,items,ino,&[],next,max_slots,min_remaining_physical)?;
            lower.check_overlay_source(identity,pin).map_err(map_view)?;
            Ok((ino,pin))
        })();
        if result.is_err(){self.fenced=true;}
        result
    }

    /// Remove an empty directory in the combined two-layer view.
    /// Negative entries inside an otherwise empty upper directory can
    /// be reclaimed only with the parent whiteout in the same commit.
    /// The caller needs permission to enumerate a lower directory;
    /// inability to prove emptiness never counts as empty.
    pub fn overlay_rmdir<LD:BlockDevice,LA:RootAuthority>(
        &mut self,authority:&mut impl RootAuthority,key:&DataKey,
        lower:&mut ReadView<'_,'_,'_,LD,LA>,identity:Identity<'_>,upper_scope:u64,
        path:&str,mtime:u64,max_slots:u64,min_remaining_physical:u64)->Result<RootPin,Error>
    {
        let result=(||{
            lower.check_overlay_source(identity,self.active_pin).map_err(map_view)?;
            let graph=self.write_base(authority,key,max_slots)?;
            let mut items=self.collect_catalog_items(&graph,key)?;
            let mut next=graph.next_inode().ok_or(Error::Authentication)?;
            let (parent,name,p,visible)=materialize_parent(&mut items,&mut next,upper_scope,path,identity,lower,mtime)?;
            let entry=dirent_index(&items,parent,name);
            let mut hidden=BTreeSet::new();
            let victim=if let Some(index)=entry{
                let Value::Dirent{child,..}=&items[index].value else{return Err(Error::InvalidContext);};
                let child=*child;
                let (kind,perms)=metadata(&items,child)?;
                if kind!=layout::FT_DIR || !permissions::permits_remove(identity,p,perms)
                    || !permissions::permits(identity,perms,Access::LIST_DIRECTORY)
                {return Err(Error::Authentication);}
                for item in &items{
                    if item.key.inode!=child{continue;}
                    match &item.value{
                        Value::Inode{..}|Value::OpaqueDirectory=>{},
                        Value::Whiteout{name}=>{hidden.insert(name.clone());},
                        _=>return Err(Error::InvalidContext),
                    }
                }
                Some(child)
            }else{None};
            if visible && !victim.is_some_and(|ino|is_opaque(&items,ino)){
            match lower.stat(path){
                Ok(stat) if stat.file_type==layout::FT_DIR=>{
                    if victim.is_none() && !permissions::permits_remove(identity,p,stat.permissions){
                        return Err(Error::Authentication);
                    }
                    for name in lower.list(path,crate::encrypted_storage::read_view::MAX_DIR_ENTRIES).map_err(map_view)?{
                        if !hidden.contains(name.as_bytes()){return Err(Error::InvalidContext);}
                    }
                },
                Ok(_) if victim.is_some()=>{}, // upper directory shadows lower non-directory
                Err(ViewError::NotFound|ViewError::Whiteout) if victim.is_some()=>{},
                Ok(_)|Err(ViewError::NotFound|ViewError::Whiteout)=>return Err(Error::InvalidContext),
                Err(e)=>return Err(map_view(e)),
            }
            }else if victim.is_none(){return Err(Error::InvalidContext);}
            let key_entry=if let Some(index)=entry{
                let k=items.remove(index).key;
                let child=victim.ok_or(Error::Authentication)?;
                items.retain(|i|i.key.inode!=child);
                k
            }else{dirent_key(&items,parent,name)?};
            items.try_reserve(1).map_err(|_|Error::InvalidContext)?;
            touch_dir(&mut items,parent,mtime)?;
            items.push(Item{key:key_entry,value:Value::Whiteout{name:name.as_bytes().to_vec()}});
            lower.check_overlay_source(identity,self.active_pin).map_err(map_view)?;
            let pin=self.commit_catalog_file(authority,&graph,key,items,0,&[],next,max_slots,min_remaining_physical)?;
            lower.check_overlay_source(identity,pin).map_err(map_view)?;
            Ok(pin)
        })();
        if result.is_err(){self.fenced=true;}
        result
    }

    /// Create a new upper regular file, using authenticated ownership
    /// and umask. A whiteout may be consumed, but a visible lower name
    /// must use copy-up instead. Parents can be materialized atomically.
    pub fn overlay_create_file<LD:BlockDevice,LA:RootAuthority>(
        &mut self,authority:&mut impl RootAuthority,key:&DataKey,
        lower:&mut ReadView<'_,'_,'_,LD,LA>,identity:Identity<'_>,upper_scope:u64,
        path:&str,mode:u16,umask:u16,content:&[u8],mtime:u64,max_slots:u64,min_remaining_physical:u64)
        ->Result<(u64,RootPin),Error>
    {
        let result=(||{
            if content.len()>MAX_READ_BYTES{return Err(Error::InvalidContext);}
            lower.check_overlay_source(identity,self.active_pin).map_err(map_view)?;
            let graph=self.write_base(authority,key,max_slots)?;
            let mut items=self.collect_catalog_items(&graph,key)?;
            let mut next=graph.next_inode().ok_or(Error::Authentication)?;
            let (parent,name,p,visible)=materialize_parent(&mut items,&mut next,upper_scope,path,identity,lower,mtime)?;
            let permissions=permissions::creation_permissions(identity,p,mode,umask,false)
                .ok_or(Error::Authentication)?;
            if visible && dirent_index(&items,parent,name).is_none(){no_lower_destination(lower,path)?;}
            let k=create_dirent_key(&mut items,parent,name)?;
            let ino=next;
            next=next.checked_add(1).ok_or(Error::InvalidContext)?;
            items.try_reserve(2).map_err(|_|Error::InvalidContext)?;
            touch_dir(&mut items,parent,mtime)?;
            items.push(Item{key:k,value:Value::Dirent{child:ino,name:name.as_bytes().to_vec()}});
            items.push(Item{key:Key::inode(ino),value:Value::Inode{file_type:layout::FT_FILE,
                size:content.len() as u64,mtime,nlink:1,permissions}});
            lower.check_overlay_source(identity,self.active_pin).map_err(map_view)?;
            let pin=self.commit_catalog_file(authority,&graph,key,items,ino,content,next,max_slots,min_remaining_physical)?;
            lower.check_overlay_source(identity,pin).map_err(map_view)?;
            Ok((ino,pin))
        })();
        if result.is_err(){self.fenced=true;}
        result
    }

    /// Trusted offline operation: copy a visible lower regular file into
    /// the upper, optionally replacing its contents or renaming it as
    /// part of the same publication. Source and destination are absolute
    /// paths relative to their respective authorized scopes. For now
    /// missing merge-directory ancestors are materialized atomically;
    /// the destination cannot overwrite a visible name. Special mode bits are not copied.
    /// The caller must exclusively own both volume leases, and must
    /// reacquire views after publication. No lower writes.
    pub fn overlay_copy_up<LD:BlockDevice,LA:RootAuthority>(
        &mut self,authority:&mut impl RootAuthority,key:&DataKey,
        lower:&mut ReadView<'_,'_,'_,LD,LA>,identity:Identity<'_>,upper_scope:u64,
        source:&str,destination:Option<&str>,replacement:Option<&[u8]>,mtime:u64,
        max_slots:u64,min_remaining_physical:u64)->Result<(u64,RootPin),Error>
    {
        self.overlay_copy_up_edit(authority,key,lower,identity,upper_scope,source,destination,
            replacement,None,mtime,max_slots,min_remaining_physical)
    }

    /// Copy a lower file and patch a byte range in the same upper CAS.
    /// Source and result may be large or sparse; only the patch is
    /// bounded to 256 KiB. Data is authenticated and copied one block at a time.
    pub fn overlay_copy_up_at<LD:BlockDevice,LA:RootAuthority>(
        &mut self,authority:&mut impl RootAuthority,key:&DataKey,
        lower:&mut ReadView<'_,'_,'_,LD,LA>,identity:Identity<'_>,upper_scope:u64,
        source:&str,offset:u64,content:&[u8],mtime:u64,max_slots:u64,min_remaining_physical:u64)
        ->Result<(u64,RootPin),Error>
    {
        if content.is_empty(){return Err(Error::InvalidContext);}
        self.overlay_copy_up_edit(authority,key,lower,identity,upper_scope,source,None,
            None,Some((offset,content)),mtime,max_slots,min_remaining_physical)
    }

    fn overlay_copy_up_edit<LD:BlockDevice,LA:RootAuthority>(
        &mut self,authority:&mut impl RootAuthority,key:&DataKey,
        lower:&mut ReadView<'_,'_,'_,LD,LA>,identity:Identity<'_>,upper_scope:u64,
        source:&str,destination:Option<&str>,replacement:Option<&[u8]>,patch:Option<(u64,&[u8])>,mtime:u64,
        max_slots:u64,min_remaining_physical:u64)->Result<(u64,RootPin),Error>
    {
        let result=(||{
            lower.check_overlay_source(identity,self.active_pin).map_err(map_view)?;
            let graph=self.write_base(authority,key,max_slots)?;
            let mut items=self.collect_catalog_items(&graph,key)?;
            let mut next=graph.next_inode().ok_or(Error::Authentication)?;
            let (src_parent,src_name,src_permissions,src_visible)=materialize_parent(&mut items,&mut next,upper_scope,source,identity,lower,mtime)?;
            // A live upper entry or a negative entry already shadows the
            // lower. Never copy a hidden file into the namespace.
            if dirent_index(&items,src_parent,src_name).is_some(){return Err(Error::InvalidContext);}
            if !src_visible{return Err(Error::InvalidContext);}
            let stat=lower.stat(source).map_err(map_view)?;
            if stat.file_type!=layout::FT_FILE || stat.permissions.mode & !0o777!=0
                || !permissions::permits(identity,stat.permissions,Access::READ)
                || replacement.is_some_and(|b|b.len()>MAX_READ_BYTES)
                || patch.is_some_and(|(_,b)|b.len()>MAX_READ_BYTES)
            {return Err(Error::Authentication);}
            if (replacement.is_some() || patch.is_some()) && !permissions::permits(identity,stat.permissions,Access::WRITE){
                return Err(Error::Authentication);
            }
            let target=destination.unwrap_or(source);
            let renaming=target!=source;
            if renaming && !permissions::permits_remove(identity,src_permissions,stat.permissions){
                return Err(Error::Authentication);
            }
            let (dst_parent,dst_name,_,dst_visible)=materialize_parent(&mut items,&mut next,upper_scope,target,identity,lower,mtime)?;
            if renaming{
                if dirent_index(&items,dst_parent,dst_name).is_some(){return Err(Error::InvalidContext);}
                if dst_visible{no_lower_destination(lower,target)?;}
            }
            let patch_end=match patch{
                Some((offset,bytes))=>offset.checked_add(bytes.len() as u64)
                    .ok_or(Error::InvalidContext)?,
                None=>0,
            };
            let size=replacement.map_or(stat.size.max(patch_end),|b|b.len() as u64);
            // Bound metadata by the admitted geometry; logical holes
            // cost no data records, even for very large sparse files.
            let record_limit=usize::try_from(max_slots.min(self.geometry.record_capacity()))
                .map_err(|_|Error::InvalidContext)?;
            let mut offsets=if replacement.is_none(){
                lower.copy_offsets(source,record_limit).map_err(map_view)?
            }else{Vec::new()};
            if let Some((offset,bytes))=patch{
                let mut start=offset/BLOCK_SIZE as u64*BLOCK_SIZE as u64;
                let count=bytes.len().div_ceil(BLOCK_SIZE)+1;
                offsets.try_reserve(count).map_err(|_|Error::InvalidContext)?;
                while start<patch_end{
                    offsets.push(start);
                    start=start.checked_add(BLOCK_SIZE as u64).ok_or(Error::InvalidContext)?;
                }
                offsets.sort_unstable();
                offsets.dedup();
            }
            if offsets.len()>record_limit{return Err(Error::InvalidContext);}
            let ino=next;
            next=next.checked_add(1).ok_or(Error::InvalidContext)?;
            let dst_key=dirent_key(&items,dst_parent,dst_name)?;
            items.try_reserve(3).map_err(|_|Error::InvalidContext)?;
            if renaming{
                let src_key=dirent_key(&items,src_parent,src_name)?;
                // Distinct names can collide in the same directory.
                items.push(Item{key:src_key,value:Value::Whiteout{name:src_name.as_bytes().to_vec()}});
                items.sort_by_key(|i|i.key);
            }
            let dst_key=if renaming{dirent_key(&items,dst_parent,dst_name)?}else{dst_key};
            touch_dir(&mut items,src_parent,mtime)?;
            touch_dir(&mut items,dst_parent,mtime)?;
            items.push(Item{key:dst_key,value:Value::Dirent{child:ino,name:dst_name.as_bytes().to_vec()}});
            items.push(Item{key:Key::inode(ino),value:Value::Inode{file_type:layout::FT_FILE,
                size,mtime,nlink:1,permissions:stat.permissions}});
            let mut updates=Vec::new();
            if let Some(bytes)=replacement{
                updates.try_reserve_exact(bytes.len().div_ceil(BLOCK_SIZE))
                    .map_err(|_|Error::InvalidContext)?;
                for (i,chunk) in bytes.chunks(BLOCK_SIZE).enumerate(){
                    updates.push(DataUpdate{key:Key{inode:ino,kind:layout::KIND_EXTENT,
                        offset:i as u64*BLOCK_SIZE as u64},input:DataInput::Bytes(chunk)});
                }
            }else{
                updates.try_reserve_exact(offsets.len()).map_err(|_|Error::InvalidContext)?;
                for offset in offsets{
                    updates.push(DataUpdate{key:Key{inode:ino,kind:layout::KIND_EXTENT,offset},
                        input:DataInput::Stream{source:0,offset}});
                }
            }
            let upper_pin=self.active_pin;
            lower.check_overlay_source(identity,upper_pin).map_err(map_view)?;
            let pin=self.commit_changes_stream(authority,&graph,key,items,&updates,next,
                max_slots,min_remaining_physical,&BTreeSet::new(),|request,plain|{
                    lower.check_overlay_source(identity,upper_pin).map_err(map_view)?;
                    let Some((id,offset))=request else{return Ok(());};
                    if id!=0{return Err(Error::InvalidContext);}
                    let expected=stat.size.saturating_sub(offset).min(BLOCK_SIZE as u64) as usize;
                    if expected!=0 && lower.read(source,offset,&mut plain[..expected]).map_err(map_view)?!=expected{
                        return Err(Error::Authentication);
                    }
                    if let Some((patch_offset,bytes))=patch{
                        let end=offset.checked_add(BLOCK_SIZE as u64).ok_or(Error::InvalidContext)?;
                        let from=offset.max(patch_offset);
                        let to=end.min(patch_end);
                        if from<to{
                            let within=(from-offset) as usize;
                            let start=(from-patch_offset) as usize;
                            let len=(to-from) as usize;
                            plain[within..within+len].copy_from_slice(&bytes[start..start+len]);
                        }
                    }
                    Ok(())
                })?;
            lower.check_overlay_source(identity,pin).map_err(map_view)?;
            Ok((ino,pin))
        })();
        if result.is_err(){self.fenced=true;}
        result
    }

    /// Remove one visible regular-file name in the overlay. If it is
    /// upper-owned, update nlink/reclaim extents and insert a negative
    /// entry in the SAME transaction. If lower-only, insert just the
    /// marker. Do not expose a lower name after unlink.
    pub fn overlay_unlink<LD:BlockDevice,LA:RootAuthority>(
        &mut self,authority:&mut impl RootAuthority,key:&DataKey,
        lower:&mut ReadView<'_,'_,'_,LD,LA>,identity:Identity<'_>,upper_scope:u64,
        path:&str,mtime:u64,max_slots:u64,min_remaining_physical:u64)->Result<RootPin,Error>
    {
        let result=(||{
            lower.check_overlay_source(identity,self.active_pin).map_err(map_view)?;
            let graph=self.write_base(authority,key,max_slots)?;
            let mut items=self.collect_catalog_items(&graph,key)?;
            let mut next=graph.next_inode().ok_or(Error::Authentication)?;
            let (parent,name,p,visible)=materialize_parent(&mut items,&mut next,upper_scope,path,identity,lower,mtime)?;
            let entry=if let Some(index)=dirent_index(&items,parent,name){
                let Value::Dirent{child,..}=&items[index].value else{return Err(Error::InvalidContext);};
                let (kind,victim)=metadata(&items,*child)?;
                if kind!=layout::FT_FILE || !permissions::permits_remove(identity,p,victim){
                    return Err(Error::Authentication);
                }
                let k=items[index].key;
                remove_regular(&mut items,index)?;
                k
            }else{
                if !visible{return Err(Error::InvalidContext);}
                let stat=lower.stat(path).map_err(map_view)?;
                if stat.file_type!=layout::FT_FILE || !permissions::permits_remove(identity,p,stat.permissions){
                    return Err(Error::Authentication);
                }
                dirent_key(&items,parent,name)?
            };
            items.try_reserve(1).map_err(|_|Error::InvalidContext)?;
            touch_dir(&mut items,parent,mtime)?;
            items.push(Item{key:entry,value:Value::Whiteout{name:name.as_bytes().to_vec()}});
            lower.check_overlay_source(identity,self.active_pin).map_err(map_view)?;
            let pin=self.commit_catalog_file(authority,&graph,key,items,0,&[],next,max_slots,min_remaining_physical)?;
            lower.check_overlay_source(identity,pin).map_err(map_view)?;
            Ok(pin)
        })();
        if result.is_err(){self.fenced=true;}
        result
    }

    /// Write a bounded byte range into an existing upper regular file.
    /// Only touched extents are replaced; unrelated references survive.
    /// A gap beyond EOF remains sparse and reads as zero. No append
    /// race: the caller holds the complete exclusive volume lease.
    pub fn overlay_write_at<LD:BlockDevice,LA:RootAuthority>(
        &mut self,authority:&mut impl RootAuthority,key:&DataKey,
        lower:&mut ReadView<'_,'_,'_,LD,LA>,identity:Identity<'_>,upper_scope:u64,
        path:&str,offset:u64,content:&[u8],mtime:u64,max_slots:u64,min_remaining_physical:u64)
        ->Result<RootPin,Error>
    {
        let result=(||{
            if content.len()>MAX_READ_BYTES{return Err(Error::InvalidContext);}
            let end=offset.checked_add(content.len() as u64).ok_or(Error::InvalidContext)?;
            lower.check_overlay_source(identity,self.active_pin).map_err(map_view)?;
            let graph=self.write_base(authority,key,max_slots)?;
            let mut items=self.collect_catalog_items(&graph,key)?;
            let (parent,name,_)=parent(&items,upper_scope,path,identity)?;
            let entry=dirent_index(&items,parent,name).ok_or(Error::InvalidContext)?;
            let Value::Dirent{child,..}=&items[entry].value else{return Err(Error::InvalidContext);};
            let child=*child;
            let (kind,p)=metadata(&items,child)?;
            if kind!=layout::FT_FILE || p.mode & !0o777!=0 ||
                !permissions::permits(identity,p,Access::WRITE){return Err(Error::Authentication);}
            if content.is_empty(){
                lower.check_overlay_source(identity,self.active_pin).map_err(map_view)?;
                return Ok(self.active_pin);
            }
            let index=inode_index(&items,child)?;
            let Value::Inode{size,mtime:time,..}=&mut items[index].value else{
                return Err(Error::InvalidEnvelope);
            };
            *size=(*size).max(end);
            *time=mtime;
            let mut updates=Vec::new();
            updates.try_reserve_exact(content.len().div_ceil(BLOCK_SIZE)+1)
                .map_err(|_|Error::InvalidContext)?;
            let mut done=0usize;
            while done<content.len(){
                let pos=offset.checked_add(done as u64).ok_or(Error::InvalidContext)?;
                let start=pos/BLOCK_SIZE as u64*BLOCK_SIZE as u64;
                // The extent codec requires the complete block range
                // to be representable, even for a short EOF tail.
                start.checked_add(BLOCK_SIZE as u64).ok_or(Error::InvalidContext)?;
                let within=(pos-start) as usize;
                let n=(content.len()-done).min(BLOCK_SIZE-within);
                let k=Key{inode:child,kind:layout::KIND_EXTENT,offset:start};
                let old=if let Ok(i)=items.binary_search_by_key(&k,|i|i.key){
                    let Value::Extent(extent)=items.remove(i).value else{return Err(Error::InvalidEnvelope);};
                    let record=RecordRef{physical:extent.slot,logical:start/BLOCK_SIZE as u64,
                        generation:extent.generation,digest:extent.digest};
                    let reference=Child{kind:block::Kind::Data,owner:child,record};
                    if graph.references().get(&extent.slot)!=Some(&reference){
                        return Err(Error::Authentication);
                    }
                    Some(reference)
                }else{None};
                updates.push(DataUpdate{key:k,input:DataInput::Patch{old,within,bytes:&content[done..done+n]}});
                done+=n;
            }
            let next=graph.next_inode().ok_or(Error::Authentication)?;
            lower.check_overlay_source(identity,self.active_pin).map_err(map_view)?;
            let pin=self.commit_changes(authority,&graph,key,items,&updates,next,
                max_slots,min_remaining_physical,&BTreeSet::new())?;
            lower.check_overlay_source(identity,pin).map_err(map_view)?;
            Ok(pin)
        })();
        if result.is_err(){self.fenced=true;}
        result
    }

    /// Resize an upper regular file, retaining untouched extents.
    /// Shrinking releases whole extents and zeros the new EOF tail.
    /// Extending allocates no data blocks; old truncated bytes cannot
    /// reappear even when extending within a previously occupied block.
    pub fn overlay_truncate_upper<LD:BlockDevice,LA:RootAuthority>(
        &mut self,authority:&mut impl RootAuthority,key:&DataKey,
        lower:&mut ReadView<'_,'_,'_,LD,LA>,identity:Identity<'_>,upper_scope:u64,
        path:&str,new_size:u64,mtime:u64,max_slots:u64,min_remaining_physical:u64)
        ->Result<RootPin,Error>
    {
        let result=(||{
            lower.check_overlay_source(identity,self.active_pin).map_err(map_view)?;
            let graph=self.write_base(authority,key,max_slots)?;
            let mut items=self.collect_catalog_items(&graph,key)?;
            let (parent,name,_)=parent(&items,upper_scope,path,identity)?;
            let entry=dirent_index(&items,parent,name).ok_or(Error::InvalidContext)?;
            let Value::Dirent{child,..}=&items[entry].value else{return Err(Error::InvalidContext);};
            let child=*child;
            let (kind,p)=metadata(&items,child)?;
            if kind!=layout::FT_FILE || p.mode & !0o777!=0 ||
                !permissions::permits(identity,p,Access::WRITE){return Err(Error::Authentication);}
            let index=inode_index(&items,child)?;
            let Value::Inode{size,mtime:time,..}=&mut items[index].value else{
                return Err(Error::InvalidEnvelope);
            };
            let old_size=*size;
            if old_size==new_size{
                lower.check_overlay_source(identity,self.active_pin).map_err(map_view)?;
                return Ok(self.active_pin);
            }
            *size=new_size;
            *time=mtime;
            let zeros=[0u8;BLOCK_SIZE];
            let mut updates=Vec::new();
            if new_size<old_size{
                items.retain(|i|i.key.inode!=child ||
                    !matches!(&i.value,Value::Extent(_)) || i.key.offset<new_size);
                let within=(new_size%BLOCK_SIZE as u64) as usize;
                if within!=0{
                    let start=new_size-within as u64;
                    let k=Key{inode:child,kind:layout::KIND_EXTENT,offset:start};
                    if let Ok(i)=items.binary_search_by_key(&k,|i|i.key){
                        let Value::Extent(extent)=items.remove(i).value else{return Err(Error::InvalidEnvelope);};
                        let reference=Child{kind:block::Kind::Data,owner:child,
                            record:RecordRef{physical:extent.slot,logical:start/BLOCK_SIZE as u64,
                                generation:extent.generation,digest:extent.digest}};
                        if graph.references().get(&extent.slot)!=Some(&reference){
                            return Err(Error::Authentication);
                        }
                        updates.push(DataUpdate{key:k,input:DataInput::Patch{
                            old:Some(reference),within,bytes:&zeros[..BLOCK_SIZE-within]}});
                    }
                }
            }
            let next=graph.next_inode().ok_or(Error::Authentication)?;
            lower.check_overlay_source(identity,self.active_pin).map_err(map_view)?;
            let pin=self.commit_changes(authority,&graph,key,items,&updates,next,
                max_slots,min_remaining_physical,&BTreeSet::new())?;
            lower.check_overlay_source(identity,pin).map_err(map_view)?;
            Ok(pin)
        })();
        if result.is_err(){self.fenced=true;}
        result
    }

    /// Replace/truncate an existing upper regular file with DAC checks.
    /// No new inode or name is allocated, and existing hardlinks remain.
    pub fn overlay_replace_upper<LD:BlockDevice,LA:RootAuthority>(
        &mut self,authority:&mut impl RootAuthority,key:&DataKey,
        lower:&mut ReadView<'_,'_,'_,LD,LA>,identity:Identity<'_>,upper_scope:u64,
        path:&str,content:&[u8],mtime:u64,max_slots:u64,min_remaining_physical:u64)
        ->Result<RootPin,Error>
    {
        let result=(||{
            if content.len()>MAX_READ_BYTES{return Err(Error::InvalidContext);}
            lower.check_overlay_source(identity,self.active_pin).map_err(map_view)?;
            let graph=self.write_base(authority,key,max_slots)?;
            let mut items=self.collect_catalog_items(&graph,key)?;
            let (parent,name,_)=parent(&items,upper_scope,path,identity)?;
            let entry=dirent_index(&items,parent,name).ok_or(Error::InvalidContext)?;
            let Value::Dirent{child,..}=&items[entry].value else{return Err(Error::InvalidContext);};
            let child=*child;
            let (kind,p)=metadata(&items,child)?;
            if kind!=layout::FT_FILE || p.mode & !0o777!=0 ||
                !permissions::permits(identity,p,Access::WRITE){return Err(Error::Authentication);}
            let index=inode_index(&items,child)?;
            let Value::Inode{size,mtime:time,..}=&mut items[index].value else{
                return Err(Error::InvalidEnvelope);
            };
            *size=content.len() as u64;
            *time=mtime;
            items.retain(|i|i.key.inode!=child || !matches!(&i.value,Value::Extent(_)));
            let next=graph.next_inode().ok_or(Error::Authentication)?;
            lower.check_overlay_source(identity,self.active_pin).map_err(map_view)?;
            let pin=self.commit_catalog_file(authority,&graph,key,items,child,content,next,
                max_slots,min_remaining_physical)?;
            lower.check_overlay_source(identity,pin).map_err(map_view)?;
            Ok(pin)
        })();
        if result.is_err(){self.fenced=true;}
        result
    }

    /// Move a self-contained upper directory or copy a lower-only tree
    /// into a new opaque upper destination and hide its source in one
    /// root publication. Refuse mixed trees that still merge with the
    /// lower, rather than silently dropping their inherited children.
    /// Lower-only trees are limited by admitted catalog geometry and
    /// physical capacity, not an arbitrary node count. Data streams
    /// block by block and preserves sparse holes.
    pub fn overlay_rename_directory<LD:BlockDevice,LA:RootAuthority>(
        &mut self,authority:&mut impl RootAuthority,key:&DataKey,
        lower:&mut ReadView<'_,'_,'_,LD,LA>,identity:Identity<'_>,upper_scope:u64,
        source:&str,destination:&str,mtime:u64,max_slots:u64,min_remaining_physical:u64)
        ->Result<RootPin,Error>
    {
        let result=(||{
            if source==destination || destination.strip_prefix(source)
                .is_some_and(|s|s.starts_with('/')){return Err(Error::InvalidContext);}
            lower.check_overlay_source(identity,self.active_pin).map_err(map_view)?;
            let graph=self.write_base(authority,key,max_slots)?;
            let mut items=self.collect_catalog_items(&graph,key)?;
            let mut next=graph.next_inode().ok_or(Error::Authentication)?;
            let (src,name,p,src_visible)=materialize_parent(&mut items,&mut next,upper_scope,
                source,identity,lower,mtime)?;
            let (dst,target,_,dst_visible)=materialize_parent(&mut items,&mut next,upper_scope,
                destination,identity,lower,mtime)?;
            if dirent_index(&items,dst,target).is_some(){return Err(Error::InvalidContext);}
            if dst_visible{no_lower_destination(lower,destination)?;}
            let record_limit=usize::try_from(max_slots.min(self.geometry.record_capacity()))
                .map_err(|_|Error::InvalidContext)?;
            // Each leaf record holds at most CAPACITY items. This
            // deliberately generous bound limits planning memory using
            // the admitted destination geometry; the exact allocation
            // plan below also charges branches, bitmap, live groups
            // and the physical reservation floor.
            let item_limit=record_limit.saturating_mul(encrypted_catalog::CAPACITY);
            let mut sources:Vec<(String,u64)>=Vec::new();
            let mut updates=Vec::new();
            if let Some(i)=dirent_index(&items,src,name){
                let Value::Dirent{child,..}=&items[i].value else{return Err(Error::InvalidContext);};
                let child=*child;
                let (kind,perms)=metadata(&items,child)?;
                if kind!=layout::FT_DIR || !permissions::permits_remove(identity,p,perms){
                    return Err(Error::Authentication);
                }
                if src_visible && !is_opaque(&items,child){
                    match lower.stat(source){
                        Err(ViewError::NotFound|ViewError::Whiteout)=>{},
                        Ok(stat) if stat.file_type!=layout::FT_DIR=>{},
                        Ok(_)=>return Err(Error::InvalidContext),
                        Err(e)=>return Err(map_view(e)),
                    }
                }
                items[i].value=Value::Whiteout{name:name.as_bytes().to_vec()};
                let k=dirent_key(&items,dst,target)?;
                items.try_reserve(1).map_err(|_|Error::InvalidContext)?;
                items.push(Item{key:k,value:Value::Dirent{child,name:target.as_bytes().to_vec()}});
                items.sort_by_key(|i|i.key);
                mark_opaque(&mut items,child)?;
            }else{
                if !src_visible{return Err(Error::InvalidContext);}
                let stat=lower.stat(source).map_err(map_view)?;
                if stat.file_type!=layout::FT_DIR || !permissions::permits_remove(identity,p,stat.permissions){
                    return Err(Error::Authentication);
                }
                let source_key=dirent_key(&items,src,name)?;
                items.try_reserve(1).map_err(|_|Error::InvalidContext)?;
                items.push(Item{key:source_key,value:Value::Whiteout{name:name.as_bytes().to_vec()}});
                items.sort_by_key(|i|i.key);
                let mut pending=Vec::new();
                pending.push((String::from(source),dst,String::from(target),true));
                while let Some((path,parent,name,root))=pending.pop(){
                    if path.len()>MAX_PATH_BYTES{return Err(Error::InvalidContext);}
                    // Every pending node needs an inode and a dirent;
                    // include already planned extents and root opacity.
                    let required=items.len().checked_add(updates.len())
                        .and_then(|n|pending.len().checked_add(1)
                            .and_then(|p|p.checked_mul(2)).and_then(|p|n.checked_add(p)))
                        .and_then(|n|n.checked_add(usize::from(root)))
                        .ok_or(Error::InvalidContext)?;
                    if required>item_limit{return Err(Error::InvalidContext);}
                    let stat=lower.stat(&path).map_err(map_view)?;
                    let directory=stat.file_type==layout::FT_DIR;
                    if (!directory && stat.file_type!=layout::FT_FILE)
                        || stat.permissions.mode & !(if directory{0o1777}else{0o777})!=0
                    {return Err(Error::InvalidContext);}
                    let ino=next;
                    next=next.checked_add(1).ok_or(Error::InvalidContext)?;
                    let k=dirent_key(&items,parent,&name)?;
                    items.try_reserve(2).map_err(|_|Error::InvalidContext)?;
                    items.push(Item{key:k,value:Value::Dirent{child:ino,name:name.into_bytes()}});
                    items.push(Item{key:Key::inode(ino),value:Value::Inode{
                        file_type:stat.file_type,size:if directory{0}else{stat.size},
                        mtime:stat.mtime,nlink:1,permissions:stat.permissions}});
                    items.sort_by_key(|i|i.key);
                    if directory{
                        if root{mark_opaque(&mut items,ino)?;}
                        let used=items.len().checked_add(updates.len())
                            .and_then(|n|pending.len().checked_mul(2).and_then(|p|n.checked_add(p)))
                            .ok_or(Error::InvalidContext)?;
                        let remaining=item_limit.checked_sub(used).ok_or(Error::InvalidContext)?/2;
                        let names=lower.copy_child_names(&path,remaining).map_err(map_view)?;
                        pending.try_reserve(names.len()).map_err(|_|Error::InvalidContext)?;
                        for name in names{
                            check_name(&name)?;
                            let len=path.len().checked_add(1+name.len()).ok_or(Error::InvalidContext)?;
                            if len>MAX_PATH_BYTES{return Err(Error::InvalidContext);}
                            let mut child_path=String::new();
                            child_path.try_reserve_exact(len).map_err(|_|Error::InvalidContext)?;
                            child_path.push_str(&path);child_path.push('/');child_path.push_str(&name);
                            pending.push((child_path,ino,name,false));
                        }
                    }else{
                        let used=items.len().checked_add(updates.len())
                            .and_then(|n|pending.len().checked_mul(2).and_then(|p|n.checked_add(p)))
                            .ok_or(Error::InvalidContext)?;
                        let remaining=record_limit.checked_sub(updates.len()).ok_or(Error::InvalidContext)?
                            .min(item_limit.checked_sub(used).ok_or(Error::InvalidContext)?);
                        let offsets=lower.copy_offsets(&path,remaining).map_err(map_view)?;
                        let source=sources.len();
                        sources.try_reserve(1).map_err(|_|Error::InvalidContext)?;
                        sources.push((path,stat.size));
                        updates.try_reserve(offsets.len()).map_err(|_|Error::InvalidContext)?;
                        for offset in offsets{
                            updates.push(DataUpdate{key:Key{inode:ino,kind:layout::KIND_EXTENT,offset},
                                input:DataInput::Stream{source,offset}});
                        }
                    }
                }
            }
            touch_dir(&mut items,src,mtime)?;
            touch_dir(&mut items,dst,mtime)?;
            let upper_pin=self.active_pin;
            lower.check_overlay_source(identity,upper_pin).map_err(map_view)?;
            let pin=self.commit_changes_stream(authority,&graph,key,items,&updates,next,
                max_slots,min_remaining_physical,&BTreeSet::new(),|request,plain|{
                    lower.check_overlay_source(identity,upper_pin).map_err(map_view)?;
                    let Some((id,offset))=request else{return Ok(());};
                    let (path,size)=sources.get(id).ok_or(Error::InvalidContext)?;
                    let n=size.saturating_sub(offset).min(BLOCK_SIZE as u64) as usize;
                    if n==0 || lower.read(path,offset,&mut plain[..n]).map_err(map_view)?!=n{
                        return Err(Error::Authentication);
                    }
                    Ok(())
                })?;
            lower.check_overlay_source(identity,pin).map_err(map_view)?;
            Ok(pin)
        })();
        if result.is_err(){self.fenced=true;}
        result
    }

    /// Rename an upper regular file without overwriting a visible target.
    /// The source name becomes a persistent whiteout in the same CAS.
    /// Hardlinks and immutable existing extents retain their inode ID.
    pub fn overlay_rename_upper<LD:BlockDevice,LA:RootAuthority>(
        &mut self,authority:&mut impl RootAuthority,key:&DataKey,
        lower:&mut ReadView<'_,'_,'_,LD,LA>,identity:Identity<'_>,upper_scope:u64,
        source:&str,destination:&str,mtime:u64,max_slots:u64,min_remaining_physical:u64)
        ->Result<RootPin,Error>
    {
        let result=(||{
            lower.check_overlay_source(identity,self.active_pin).map_err(map_view)?;
            let graph=self.write_base(authority,key,max_slots)?;
            let mut items=self.collect_catalog_items(&graph,key)?;
            let (src,name,p)=parent(&items,upper_scope,source,identity)?;
            let mut next=graph.next_inode().ok_or(Error::Authentication)?;
            let (dst,target,_,dst_visible)=materialize_parent(&mut items,&mut next,upper_scope,destination,identity,lower,mtime)?;
            let index=dirent_index(&items,src,name).ok_or(Error::InvalidContext)?;
            let Value::Dirent{child,..}=&items[index].value else{return Err(Error::InvalidContext);};
            let child=*child;
            let (kind,victim)=metadata(&items,child)?;
            if kind!=layout::FT_FILE || !permissions::permits_remove(identity,p,victim){
                return Err(Error::Authentication);
            }
            if dirent_index(&items,dst,target).is_some(){return Err(Error::InvalidContext);}
            if dst_visible{no_lower_destination(lower,destination)?;}
            let k=dirent_key(&items,dst,target)?;
            items.try_reserve(1).map_err(|_|Error::InvalidContext)?;
            items[index].value=Value::Whiteout{name:name.as_bytes().to_vec()};
            touch_dir(&mut items,src,mtime)?;
            touch_dir(&mut items,dst,mtime)?;
            items.push(Item{key:k,value:Value::Dirent{child,name:target.as_bytes().to_vec()}});
            lower.check_overlay_source(identity,self.active_pin).map_err(map_view)?;
            let pin=self.commit_catalog_file(authority,&graph,key,items,child,&[],next,max_slots,min_remaining_physical)?;
            lower.check_overlay_source(identity,pin).map_err(map_view)?;
            Ok(pin)
        })();
        if result.is_err(){self.fenced=true;}
        result
    }
}
