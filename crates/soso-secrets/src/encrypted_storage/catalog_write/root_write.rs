//! Changes to the root of a running system, one transaction each.
//!
//! The mount keeps its verified graph between calls, and a refusal must not
//! close it for everybody else: only a failure of the disk, the TPM or the
//! catalog itself does. Names and permissions are resolved by the caller,
//! `read_view::root`, under the same exclusive borrow.
use super::*;
use crate::encrypted_storage::read_view::ViewError;

pub(in crate::encrypted_storage) enum Edit<'a>{
    Create{parent:u64,name:&'a str,file_type:u8,permissions:layout::InodePermissions},
    Remove{parent:u64,name:&'a str},
    /// `replace`: the new name exists and goes away in the same transaction.
    Rename{from:(u64,&'a str),to:(u64,&'a str),replace:bool},
    Link{ino:u64,parent:u64,name:&'a str},
    Attributes{ino:u64,permissions:Option<layout::InodePermissions>,mtime:Option<u64>},
    Write{ino:u64,offset:u64,data:&'a [u8]},
    Resize{ino:u64,size:u64},
}

/// The mount asked the authority at the start of the change, and holds the
/// volume for itself. The exchange is what decides, and it compares again.
struct Pinned<'a,A>{pin:RootPin,authority:&'a mut A}
impl<A:RootAuthority> RootAuthority for Pinned<'_,A>{
    fn current(&mut self)->Result<RootPin,Error>{Ok(self.pin)}
    fn compare_exchange(&mut self,old:RootPin,next:RootPin)->Result<(),Error>{
        if old!=self.pin{return Err(Error::Authentication);}
        self.authority.compare_exchange(old,next)?;
        self.pin=next;
        Ok(())
    }
    fn physical_floor(&mut self,root:RootCommitment,blocks:u64)->Result<u64,Error>{
        self.authority.physical_floor(root,blocks)
    }
}

/// Remove one name, and its inode with the last one. Directories only empty.
fn drop_entry(items:&mut Vec<Item>,parent:u64,name:&str)->Result<(),ViewError>{
    let index=dirent_index(items,parent,name).ok_or(ViewError::NotFound)?;
    let Value::Dirent{child,..}=&items[index].value else{return Err(ViewError::NotFound);};
    let child=*child;
    if items.iter().any(|i|i.key.inode==child &&
        matches!(&i.value,Value::Dirent{..}|Value::Whiteout{..})){return Err(ViewError::NotEmpty);}
    items.remove(index);
    let inode=inode_index(items,child)?;
    let Value::Inode{nlink,..}=&mut items[inode].value else{return Err(Error::InvalidEnvelope.into());};
    if *nlink>1{*nlink-=1;}else{items.retain(|i|i.key.inode!=child);}
    Ok(())
}

impl<D:BlockDevice> Storage<'_,D>{
    /// Blocks that only a change which frees space may use. Such a change
    /// rewrites at most every metadata record and one cut block.
    fn removal_reserve(&self,graph:&VerifiedGraph)->Result<u64,Error>{
        let metadata=graph.references().values().filter(|c|c.kind!=block::Kind::Data).count() as u64;
        self.geometry.physical_cost((metadata+1).min(self.geometry.record_capacity()))
    }

    /// Returns the verified graph of the new root. After an error the old
    /// graph is still the current one, unless the storage was fenced.
    pub(in crate::encrypted_storage) fn edit_catalog(&mut self,authority:&mut impl RootAuthority,
        graph:&VerifiedGraph,key:&DataKey,edit:Edit<'_>,now:u64,max_slots:u64)
        ->Result<VerifiedGraph,ViewError>
    {
        let result=self.edit_catalog_inner(authority,graph,key,edit,now,max_slots);
        if matches!(&result,Err(ViewError::Storage(_))){self.fenced=true;}
        result
    }

    fn edit_catalog_inner(&mut self,authority:&mut impl RootAuthority,
        graph:&VerifiedGraph,key:&DataKey,edit:Edit<'_>,now:u64,max_slots:u64)
        ->Result<VerifiedGraph,ViewError>
    {
        self.check_catalog(authority,graph,key)?;
        if !self.staged.is_empty() || !self.sidecars.is_empty(){return Err(Error::Authentication.into());}
        let mut next=graph.next_inode().ok_or(Error::Authentication)?;
        let mut items=self.collect_catalog_items(graph,key)?;
        items.try_reserve(2).map_err(|_|ViewError::Limit)?;
        let mut updates=Vec::new();
        let mut frees=false;
        match edit{
            Edit::Create{parent,name,file_type,permissions}=>{
                let ino=next;
                next=next.checked_add(1).ok_or(ViewError::NoSpace)?;
                let entry=create_dirent_key(&mut items,parent,name)?;
                touch_dir(&mut items,parent,now)?;
                items.push(Item{key:entry,value:Value::Dirent{child:ino,name:name.as_bytes().to_vec()}});
                items.push(Item{key:Key::inode(ino),value:Value::Inode{file_type,size:0,mtime:now,
                    nlink:1,permissions}});
            },
            Edit::Remove{parent,name}=>{
                frees=true;
                drop_entry(&mut items,parent,name)?;
                touch_dir(&mut items,parent,now)?;
            },
            Edit::Rename{from,to,replace}=>{
                if replace{drop_entry(&mut items,to.0,to.1)?;}
                let index=dirent_index(&items,from.0,from.1).ok_or(ViewError::NotFound)?;
                let Value::Dirent{child,..}=items.remove(index).value else{return Err(ViewError::NotFound);};
                let entry=create_dirent_key(&mut items,to.0,to.1)?;
                touch_dir(&mut items,from.0,now)?;
                touch_dir(&mut items,to.0,now)?;
                items.push(Item{key:entry,value:Value::Dirent{child,name:to.1.as_bytes().to_vec()}});
            },
            Edit::Link{ino,parent,name}=>{
                let entry=create_dirent_key(&mut items,parent,name)?;
                let index=inode_index(&items,ino)?;
                let Value::Inode{nlink,..}=&mut items[index].value else{return Err(Error::InvalidEnvelope.into());};
                *nlink=nlink.checked_add(1).ok_or(ViewError::Limit)?;
                touch_dir(&mut items,parent,now)?;
                items.push(Item{key:entry,value:Value::Dirent{child:ino,name:name.as_bytes().to_vec()}});
            },
            Edit::Attributes{ino,permissions:new,mtime:time}=>{
                let index=inode_index(&items,ino)?;
                let Value::Inode{permissions,mtime,..}=&mut items[index].value else{
                    return Err(Error::InvalidEnvelope.into());
                };
                if let Some(new)=new{*permissions=new;}
                if let Some(time)=time{*mtime=time;}
            },
            Edit::Write{ino,offset,data}=>{
                let index=inode_index(&items,ino)?;
                let Value::Inode{size,mtime,..}=&mut items[index].value else{
                    return Err(Error::InvalidEnvelope.into());
                };
                *size=(*size).max(offset.checked_add(data.len() as u64).ok_or(ViewError::NoSpace)?);
                *mtime=now;
                updates=patch_extents(&mut items,graph,ino,offset,data)?;
            },
            Edit::Resize{ino,size:new}=>{
                let index=inode_index(&items,ino)?;
                let Value::Inode{size,mtime,..}=&mut items[index].value else{
                    return Err(Error::InvalidEnvelope.into());
                };
                frees=new<*size;
                *size=new;
                *mtime=now;
                if frees{updates=cut_extents(&mut items,graph,ino,new)?;}
            },
        }
        // The floor of the volume always applies; this goes on top of it.
        let floor=if frees{0}else{
            authority.physical_floor(self.active,self.geometry.physical_blocks())?
                .checked_add(self.removal_reserve(graph)?).ok_or(Error::InvalidContext)?
        };
        let pin=self.active_pin;
        match self.commit_changes_stream(&mut Pinned{pin,authority},graph,key,items,&updates,next,
            max_slots,floor,&BTreeSet::new(),Check::Changes,|request,_|{
                if request.is_none(){Ok(())}else{Err(Error::InvalidContext)}
            }){
            Ok((_,new)) if new.root()==self.active=>Ok(new),
            Ok(_)=>Err(Error::Authentication.into()),
            // The plan did not fit and nothing was written.
            Err(Error::InvalidContext) if !self.fenced && !self.root_staged && !self.sequence_admitted
                && self.staged.is_empty() && self.sidecars.is_empty()=>Err(ViewError::NoSpace),
            Err(e)=>Err(e.into()),
        }
    }
}
