//! Changes to the root of a running system, one transaction each.
//!
//! The mount keeps its verified graph between calls, and a refusal must not
//! close it for everybody else: only a failure of the disk, the TPM or the
//! catalog itself does. Names and permissions are resolved by the caller,
//! `read_view::root`, under the same exclusive borrow.
use super::*;
use super::partial::{self,Change,Opened};
use super::group::Group;
use crate::encrypted_storage::read_view::ViewError;

#[derive(Clone,Copy)]
pub(in crate::encrypted_storage) enum Edit<'a>{
    /// `target`: where a symbolic link leads, and empty for anything else.
    Create{parent:u64,name:&'a str,file_type:u8,permissions:layout::InodePermissions,target:&'a str},
    Remove{parent:u64,name:&'a str},
    /// `replace`: the new name exists and goes away in the same transaction.
    Rename{from:(u64,&'a str),to:(u64,&'a str),replace:bool},
    Link{ino:u64,parent:u64,name:&'a str},
    Attributes{ino:u64,permissions:Option<layout::InodePermissions>,mtime:Option<u64>},
    Write{ino:u64,offset:u64,data:&'a [u8]},
    Resize{ino:u64,size:u64},
}

impl Edit<'_>{
    /// The directories whose names it reads or changes.
    fn directories(&self)->[Option<u64>;2]{
        match self{
            Self::Create{parent,..}|Self::Remove{parent,..}|Self::Link{parent,..}=>[Some(*parent),None],
            Self::Rename{from,to,..}=>[Some(from.0),Some(to.0)],
            _=>[None,None],
        }
    }
    /// The name that goes away together with what it leads to.
    fn victim(&self)->Option<(u64,&str)>{
        match self{
            Self::Remove{parent,name}=>Some((*parent,*name)),
            Self::Rename{to,replace:true,..}=>Some((to.0,to.1)),
            _=>None,
        }
    }
    /// The inode it changes, and which of its bytes.
    fn contents(&self)->Option<(u64,Option<(u64,u64)>)>{
        match self{
            Self::Link{ino,..}|Self::Attributes{ino,..}=>Some((*ino,None)),
            Self::Write{ino,offset,data}=>Some((*ino,Some((*offset,offset.saturating_add(data.len() as u64))))),
            Self::Resize{ino,size}=>Some((*ino,Some((*size,u64::MAX)))),
            _=>None,
        }
    }
}

/// An edit worked out against the catalog, without writing anything.
pub(super) struct Prepared<'a>{
    pub(super) changes:Vec<Change>,
    pub(super) updates:Vec<DataUpdate<'a>>,
    pub(super) next:u64,
    /// It gives back space and may use the reserve kept for that.
    pub(super) frees:bool,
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
    pub(super) fn removal_reserve(&self,graph:&VerifiedGraph)->Result<u64,Error>{
        let metadata=graph.references().values().filter(|c|c.kind!=block::Kind::Data).count() as u64;
        self.geometry.physical_cost((metadata+1).min(self.geometry.record_capacity()))
    }

    /// What the mount shows between two keys: the disk and the group on top.
    fn load_current(&mut self,graph:&VerifiedGraph,key:&DataKey,group:&mut Group,
        lower:Key,upper:Key,found:&mut BTreeMap<Key,Value>)->Result<(),Error>
    {
        self.load_items(graph,key,&mut group.nodes,lower,upper,found)?;
        group.cover(lower,upper,found);
        Ok(())
    }

    /// Every item that the edit looks at or changes, and no other. A name is
    /// looked up in its whole directory: collision chains may have gaps.
    fn load_edited(&mut self,graph:&VerifiedGraph,key:&DataKey,group:&mut Group,edit:&Edit<'_>)
        ->Result<BTreeMap<Key,Value>,Error>
    {
        let mut found=BTreeMap::new();
        let whole=|ino:u64|(Key{inode:ino,kind:0,offset:0},Key{inode:ino,kind:u8::MAX,offset:u64::MAX});
        for ino in edit.directories().into_iter().flatten(){
            let (lower,upper)=whole(ino);
            self.load_current(graph,key,group,lower,upper,&mut found)?;
        }
        if let Some((parent,name))=edit.victim(){
            let child=found.iter().find_map(|(k,value)|match value{
                Value::Dirent{child,name:n} if k.inode==parent && n.as_slice()==name.as_bytes()=>Some(*child),
                _=>None,
            });
            if let Some(child)=child{
                let (lower,upper)=whole(child);
                self.load_current(graph,key,group,lower,upper,&mut found)?;
            }
        }
        if let Some((ino,bytes))=edit.contents(){
            self.load_current(graph,key,group,Key::inode(ino),Key::inode(ino),&mut found)?;
            if let Some((start,end))=bytes{
                let at=|offset|Key{inode:ino,kind:layout::KIND_EXTENT,offset};
                self.load_current(graph,key,group,at(start/BLOCK_SIZE as u64*BLOCK_SIZE as u64),at(end),&mut found)?;
            }
        }
        Ok(found)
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
        let mut alone=Group::default();
        let Prepared{changes,updates,next,frees}=self.prepare_edit(graph,key,&mut alone,edit,now)?;
        self.publish_changes(authority,graph,key,alone.nodes,changes,&updates,next,frees,max_slots)
    }

    /// Work out what an edit changes, over the disk and the group.
    pub(super) fn prepare_edit<'a>(&mut self,graph:&VerifiedGraph,key:&DataKey,group:&mut Group,
        edit:Edit<'a>,now:u64)->Result<Prepared<'a>,ViewError>
    {
        let mut next=group.next_inode().or(graph.next_inode()).ok_or(Error::Authentication)?;
        // `items` is only the part of the catalog involved.
        let before=self.load_edited(graph,key,group,&edit)?;
        let mut items=Vec::new();
        items.try_reserve(before.len()+2).map_err(|_|ViewError::Limit)?;
        items.extend(before.iter().map(|(k,value)|Item{key:*k,value:value.clone()}));
        let mut updates=Vec::new();
        let mut frees=false;
        match edit{
            Edit::Create{parent,name,file_type,permissions,target}=>{
                let ino=next;
                next=next.checked_add(1).ok_or(ViewError::NoSpace)?;
                let entry=create_dirent_key(&mut items,parent,name)?;
                touch_dir(&mut items,parent,now)?;
                items.push(Item{key:entry,value:Value::Dirent{child:ino,name:name.as_bytes().to_vec()}});
                items.push(Item{key:Key::inode(ino),value:Value::Inode{file_type,
                    size:target.len() as u64,mtime:now,nlink:1,permissions}});
                updates=patch_extents(&mut items,graph,ino,0,target.as_bytes())?;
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
        Ok(Prepared{changes:partial::differences(before,items)?,updates,next,frees})
    }

    /// One transaction with these changes. `nodes` were read from `graph`.
    pub(super) fn publish_changes(&mut self,authority:&mut impl RootAuthority,graph:&VerifiedGraph,
        key:&DataKey,nodes:Opened,changes:Vec<Change>,updates:&[DataUpdate<'_>],next:u64,frees:bool,
        max_slots:u64)->Result<VerifiedGraph,ViewError>
    {
        // The floor of the volume always applies; this goes on top of it.
        let floor=if frees{0}else{
            authority.physical_floor(self.active,self.geometry.physical_blocks())?
                .checked_add(self.removal_reserve(graph)?).ok_or(Error::InvalidContext)?
        };
        let count=|f:fn(&Change)->bool|changes.iter().filter(|c|f(c)).count();
        let total=(graph.items()+count(|c|c.new.is_some())+updates.len())
            .checked_sub(count(|c|c.old.is_some())).ok_or(Error::Authentication)?;
        // A catalog of a single leaf has no subtrees to leave alone.
        let contents=if total<=encrypted_catalog::CAPACITY{
            Contents::Whole(partial::merge(self.collect_catalog_items(graph,key)?,&changes)?)
        }else{Contents::Part{changes,nodes}};
        let pin=self.active_pin;
        match self.commit_contents(&mut Pinned{pin,authority},graph,key,contents,updates,next,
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
