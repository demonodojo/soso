//! The whole catalog as the root of a running system. One verified mount
//! serves every task: each call brings the identity of its caller, and
//! permissions are checked again on every call.
//!
//! Inode numbers leave this module because the kernel keeps them in its own
//! descriptors. They must never be accepted from user space. A number is
//! never used again, so one that was deleted is not found; a path may name
//! another object later, and `locate` follows a directory that was renamed.
//!
//! A symbolic link is followed with the permissions of the caller and never
//! leaves this root. Removing or renaming a name acts on the link itself.
//!
//! Every change is one transaction, selected in the root authority before the
//! call returns. With `gather_changes` several go in the same one: each call
//! returns when the change is visible, and it is durable after `sync`. A cut
//! in between loses the last changes, all of the group or none of it.
//!
//! A refusal or a full volume leaves the mount as it was. Any
//! failure of the disk, the authority or the catalog closes it for good,
//! because whether the change was selected is only known by opening again.
//!
//! Every block is still opened against the digests verified at the mount, so
//! a disk that changes is caught by the read itself. The root authority only
//! tells whether a newer root was selected elsewhere. Asking it costs several
//! TPM commands, so it is asked at the mount and on every `recheck`, and the
//! caller decides how old that answer may be.
use super::*;
use crate::encrypted_storage::catalog_write::{group::Group,root_write::Edit};

/// Symbolic links followed in one path, as in the other v12 root.
const MAX_LINKS:usize=40;
/// Largest offset a caller can name.
const MAX_SIZE:u64=i64::MAX as u64;

pub struct Found{
    pub ino:u64,
    pub stat:Stat,
    /// Absolute, without `.`, `..` or repeated separators.
    pub path:String,
}

/// Object safe: the kernel does not know the device nor the root authority.
pub trait Root{
    /// Requires SEARCH on every directory crossed and nothing on the result.
    /// `..` stops at the root. Symbolic links are followed; `Symlink`: too
    /// many of them.
    fn lookup(&mut self,id:Identity<'_>,path:&str)->Result<Found>;
    /// The same, but a link in the last place is the result.
    fn entry(&mut self,id:Identity<'_>,path:&str)->Result<Found>;
    /// Where a link leads. `InvalidPath`: it is not a link.
    fn read_link(&mut self,id:Identity<'_>,path:&str)->Result<String>;
    fn stat(&mut self,ino:u64)->Result<Stat>;
    /// Requires READ. The output is cleared on failure.
    fn read(&mut self,id:Identity<'_>,ino:u64,offset:u64,out:&mut [u8])->Result<usize>;
    /// Names and inodes in lexical order. Requires LIST_DIRECTORY.
    fn list(&mut self,id:Identity<'_>,ino:u64)->Result<Vec<(String,u64)>>;
    /// Ask the root authority again. A failure closes the mount for good.
    fn recheck(&mut self)->Result<()>;
    /// A whole program. Requires READ and EXECUTE.
    fn load(&mut self,id:Identity<'_>,path:&str,max:u64)->Result<Vec<u8>>;
    /// Current path of a directory, tried first where it was last seen.
    fn locate(&mut self,id:Identity<'_>,ino:u64,hint:&str)->Result<String>;

    /// Make every change so far durable, in one transaction. `NoSpace`: the
    /// device has no room now; the changes stay visible but not durable.
    fn sync(&mut self)->Result<()>;
    /// Whether some change is not durable yet.
    fn pending(&self)->bool;
    /// Changes accepted since the mount, to tell whether a call made any.
    fn changes(&self)->u64;
    /// Blocks of content that the volume can hold, and how many more now.
    /// The second is an estimate: the tree also grows with them.
    fn space(&mut self)->Result<(u64,u64)>;

    // Changes. The parent of every name needs WRITE and SEARCH, and the
    // sticky bit protects the names of others. `now` dates what changes.

    /// A new empty file or directory of the caller. Never replaces a name.
    fn create(&mut self,id:Identity<'_>,path:&str,mode:u16,directory:bool,now:u64)->Result<u64>;
    /// A link of the caller. What it leads to need not exist.
    fn symlink(&mut self,id:Identity<'_>,target:&str,path:&str,now:u64)->Result<()>;
    /// One name. `kind` refuses the other type, and a link counts as a file;
    /// a directory must be empty.
    fn remove(&mut self,id:Identity<'_>,path:&str,kind:Option<u8>,now:u64)->Result<()>;
    /// Replaces a file with a file or an empty directory with a directory.
    fn rename(&mut self,id:Identity<'_>,from:&str,to:&str,now:u64)->Result<()>;
    /// Only the owner of a file may give it another name.
    fn link(&mut self,id:Identity<'_>,from:&str,to:&str,now:u64)->Result<()>;
    fn chmod(&mut self,id:Identity<'_>,path:&str,mode:u16)->Result<()>;
    /// The owner may choose one of its groups. `admin`: the kernel has
    /// checked that the caller administers the accounts.
    fn chown(&mut self,id:Identity<'_>,path:&str,uid:Option<u32>,gid:Option<u32>,admin:bool)->Result<()>;
    fn utime(&mut self,id:Identity<'_>,path:&str,mtime:u64)->Result<()>;
    /// At `offset`, or at the end. Returns where the written range ends.
    /// Requires WRITE. All of it or nothing.
    fn write(&mut self,id:Identity<'_>,ino:u64,offset:Option<u64>,data:&[u8],now:u64)->Result<u64>;
    /// Requires WRITE. Growing leaves a hole that reads as zeros.
    fn resize(&mut self,id:Identity<'_>,ino:u64,size:u64,now:u64)->Result<()>;
}

/// What the authority answered last. It cannot publish anything.
struct Confirmed(RootPin);
impl RootAuthority for Confirmed{
    fn current(&mut self)->core::result::Result<RootPin,Error>{Ok(self.0)}
    fn compare_exchange(&mut self,_:RootPin,_:RootPin)->core::result::Result<(),Error>{
        Err(Error::Authentication)
    }
}

pub struct RootView<'s,'d,D,A>{
    storage:&'s mut Storage<'d,D>,
    authority:&'s mut A,
    key:&'s DataKey,
    /// Absent only while a call is using it.
    graph:Option<VerifiedGraph>,
    max_slots:u64,
    gathers:bool,
    /// Accepted and not published.
    group:Group,
    changes:u64,
}
impl<'s,'d,D:BlockDevice,A:RootAuthority> RootView<'s,'d,D,A>{
    pub fn open(storage:&'s mut Storage<'d,D>,authority:&'s mut A,key:&'s DataKey,max_slots:u64)
        ->Result<Self>{
        let ReadView{storage,authority,key,graph,..}=ReadView::open(storage,authority,key,
            Identity{uid:0,gid:0,groups:&[]},layout::ROOT_INODE,max_slots)?;
        Ok(Self{storage,authority,key,graph:Some(graph),max_slots,gathers:false,group:Group::default(),changes:0})
    }
    /// From now on a change is durable only after `sync`. The caller decides
    /// how long it may take.
    pub fn gather_changes(mut self)->Self{self.gathers=true;self}
    fn with<T>(&mut self,identity:Identity<'_>,
        f:impl FnOnce(&mut ReadView<'_,'d,'_,D,Confirmed>)->Result<T>)->Result<T>{
        let graph=self.graph.take().ok_or(ViewError::Storage(Error::Authentication))?;
        // The pin that the mount and every recheck compared with the authority.
        let mut confirmed=Confirmed(self.storage.active_pin);
        core::mem::swap(&mut self.storage.group,&mut self.group);
        let mut view=ReadView{storage:&mut *self.storage,authority:&mut confirmed,key:self.key,
            graph,identity,root:layout::ROOT_INODE,mounts:Vec::new()};
        let result=f(&mut view);
        self.graph=Some(view.graph);
        core::mem::swap(&mut self.storage.group,&mut self.group);
        // There is no lower layer that a whiteout could hide here.
        result.map_err(|e|if e==ViewError::Whiteout{ViewError::NotFound}else{e})
    }
    /// The graph kept since the last change is the one that reading the
    /// whole volume gives.
    #[cfg(test)]
    pub(in crate::encrypted_storage) fn graph_is_exact(&mut self)->bool{
        let whole=self.storage.verify_current(self.key,self.max_slots).unwrap();
        self.graph.as_ref()==Some(&whole)
    }
    /// Stop comparing plans, which reads the whole tree, to count reads.
    #[cfg(test)]
    pub(in crate::encrypted_storage) fn plan_once(&mut self){self.storage.compare_plans=false;}
    /// Look at the catalog as the caller, before deciding on a change.
    fn plan<T>(&mut self,identity:Identity<'_>,
        f:impl FnOnce(&mut ReadView<'_,'d,'_,D,Confirmed>)->Result<T>)->Result<T>{
        self.with(identity,|view|{
            let result=view.check().and_then(|()|f(view));
            view.finish(result)
        })
    }
    fn commit(&mut self,edit:Edit<'_>,now:u64)->Result<()>{
        self.apply(edit,now)?;
        self.changes+=1;
        Ok(())
    }
    fn apply(&mut self,edit:Edit<'_>,now:u64)->Result<()>{
        // The second time the group is new. What does not fit in a new one
        // goes alone.
        while self.gathers{
            let graph=self.graph.as_ref().ok_or(ViewError::Storage(Error::Authentication))?;
            if self.storage.gather(self.authority,graph,self.key,&mut self.group,edit,now)?{return Ok(());}
            if self.group.is_empty(graph){break;}
            self.sync()?;
        }
        // What it kept in memory belongs to the graph that now changes.
        self.group=Group::default();
        let graph=self.graph.take().ok_or(ViewError::Storage(Error::Authentication))?;
        match self.storage.edit_catalog(self.authority,&graph,self.key,edit,now,self.max_slots){
            Ok(new)=>{self.graph=Some(new);Ok(())},
            Err(e)=>{self.graph=Some(graph);Err(e)},
        }
    }
}

/// The directory that holds the last name of a path the caller may change.
struct Place<'p>{dir:u64,stat:Stat,name:&'p str,above:Vec<u64>}
fn place<'p,D:BlockDevice,A:RootAuthority>(view:&mut ReadView<'_,'_,'_,D,A>,path:&'p str)->Result<Place<'p>>{
    let (prefix,name)=path.rsplit_once('/').ok_or(ViewError::InvalidPath)?;
    if matches!(name,""|"."|".."){return Err(ViewError::InvalidPath);}
    let (found,above)=walk_through(view,if prefix.is_empty(){"/"}else{prefix},true)?;
    if found.stat.file_type!=layout::FT_DIR{return Err(ViewError::NotDirectory);}
    if !permissions::permits(view.identity,found.stat.permissions,Access::CHANGE_DIRECTORY){
        return Err(ViewError::Denied);
    }
    Ok(Place{dir:found.ino,stat:found.stat,name,above})
}
/// Also refuses a name that could not be stored.
fn occupant<D:BlockDevice,A:RootAuthority>(view:&mut ReadView<'_,'_,'_,D,A>,place:&Place<'_>)
    ->Result<Option<(u64,Stat)>>{
    match view.child_or_link(place.dir,place.name){
        Ok(found)=>Ok(Some(found)),
        Err(ViewError::NotFound|ViewError::Whiteout)=>Ok(None),
        Err(e)=>Err(e),
    }
}
fn removable<D:BlockDevice,A:RootAuthority>(view:&ReadView<'_,'_,'_,D,A>,place:&Place<'_>,victim:Stat)
    ->Result<()>{
    if permissions::permits_remove(view.identity,place.stat.permissions,victim.permissions){Ok(())}
    else{Err(ViewError::Denied)}
}
fn owned(id:Identity<'_>,stat:Stat)->Result<()>{
    if id.uid==stat.permissions.uid && id.uid!=u32::MAX{Ok(())}else{Err(ViewError::Denied)}
}
fn writable_file(id:Identity<'_>,stat:Stat)->Result<()>{
    if stat.file_type!=layout::FT_FILE{return Err(ViewError::NotFile);}
    if permissions::permits(id,stat.permissions,Access::WRITE){Ok(())}else{Err(ViewError::Denied)}
}

fn walk<D:BlockDevice,A:RootAuthority>(view:&mut ReadView<'_,'_,'_,D,A>,path:&str)->Result<Found>{
    walk_through(view,path,true).map(|(found,_)|found)
}
fn link_target<D:BlockDevice,A:RootAuthority>(view:&mut ReadView<'_,'_,'_,D,A>,ino:u64,stat:Stat)
    ->Result<String>{
    let size=usize::try_from(stat.size).ok().filter(|&n|n>0 && n<=layout::SYMLINK_MAX)
        .ok_or(Error::InvalidEnvelope)?;
    let mut bytes=Vec::new();
    bytes.try_reserve_exact(size).map_err(|_|ViewError::Limit)?;
    bytes.resize(size,0);
    let n=view.storage.read_contents(&mut *view.authority,&view.graph,view.key,ino,
        layout::FT_SYMLINK,0,&mut bytes)?;
    if n!=size{return Err(Error::Authentication.into());}
    Ok(String::from_utf8(bytes).map_err(|_|Error::InvalidEnvelope)?)
}
/// Also the directories from the root down to the result, itself included.
/// `follow`: also a link in the last place.
fn walk_through<D:BlockDevice,A:RootAuthority>(view:&mut ReadView<'_,'_,'_,D,A>,path:&str,follow:bool)
    ->Result<(Found,Vec<u64>)>{
    if !path.starts_with('/') || path.len()>MAX_PATH_BYTES || path.as_bytes().contains(&0){
        return Err(ViewError::InvalidPath);
    }
    // What is left, from the end.
    let mut pending:Vec<String>=path.rsplit('/').map(String::from).collect();
    let mut links=0;
    let mut crossed:Vec<(u64,String)>=Vec::new();
    let mut ino=layout::ROOT_INODE;
    let mut stat=view.inode(ino)?;
    while let Some(part)=pending.pop(){
        // Also for `.` and for what follows a final separator.
        if stat.file_type!=layout::FT_DIR{return Err(ViewError::NotDirectory);}
        match part.as_str(){
            ""|"."=>{},
            ".."=>{
                if !permissions::permits(view.identity,stat.permissions,Access::SEARCH){
                    return Err(ViewError::Denied);
                }
                crossed.pop();
                ino=crossed.last().map_or(layout::ROOT_INODE,|c|c.0);
                stat=view.inode(ino)?;
            },
            name=>{
                let (child,found)=view.child_or_link(ino,name)?;
                if found.file_type==layout::FT_SYMLINK && (follow || !pending.is_empty()){
                    links+=1;
                    if links>MAX_LINKS{return Err(ViewError::Symlink);}
                    let target=link_target(view,child,found)?;
                    if target.starts_with('/'){
                        crossed.clear();
                        ino=layout::ROOT_INODE;
                        stat=view.inode(ino)?;
                    }
                    pending.extend(target.rsplit('/').map(String::from));
                    if pending.iter().map(|p|p.len()+1).sum::<usize>()>MAX_PATH_BYTES+1{
                        return Err(ViewError::InvalidPath);
                    }
                    continue;
                }
                (ino,stat)=(child,found);
                crossed.try_reserve(1).map_err(|_|ViewError::Limit)?;
                crossed.push((ino,part));
            },
        }
    }
    let mut canonical=String::new();
    for (_,name) in &crossed{canonical.push('/');canonical.push_str(name);}
    if canonical.is_empty(){canonical.push('/');}
    if canonical.len()>MAX_PATH_BYTES{return Err(ViewError::InvalidPath);}
    Ok((Found{ino,stat,path:canonical},crossed.iter().map(|c|c.0).collect()))
}

impl<D:BlockDevice,A:RootAuthority> Root for RootView<'_,'_,D,A>{
    fn lookup(&mut self,id:Identity<'_>,path:&str)->Result<Found>{
        self.with(id,|view|{
            let result=(||{view.check()?;walk(view,path)})();
            view.finish(result)
        })
    }
    fn entry(&mut self,id:Identity<'_>,path:&str)->Result<Found>{
        self.plan(id,|view|walk_through(view,path,false).map(|(found,_)|found))
    }
    fn read_link(&mut self,id:Identity<'_>,path:&str)->Result<String>{
        self.plan(id,|view|{
            let (found,_)=walk_through(view,path,false)?;
            if found.stat.file_type!=layout::FT_SYMLINK{return Err(ViewError::InvalidPath);}
            link_target(view,found.ino,found.stat)
        })
    }
    fn recheck(&mut self)->Result<()>{
        let graph=self.graph.as_ref().ok_or(ViewError::Storage(Error::Authentication))?;
        let result=self.storage.check_catalog(self.authority,graph,self.key);
        if result.is_err(){self.storage.fenced=true;}
        Ok(result?)
    }
    fn sync(&mut self)->Result<()>{
        let graph=self.graph.as_ref().ok_or(ViewError::Storage(Error::Authentication))?;
        if let Some(new)=self.storage.publish_group(self.authority,graph,self.key,&mut self.group,self.max_slots)?{
            self.graph=Some(new);
        }
        Ok(())
    }
    fn pending(&self)->bool{
        self.graph.as_ref().is_some_and(|graph|!self.group.is_empty(graph))
    }
    fn changes(&self)->u64{self.changes}
    fn space(&mut self)->Result<(u64,u64)>{
        let graph=self.graph.as_ref().ok_or(ViewError::Storage(Error::Authentication))?;
        Ok(self.storage.content_space(self.authority,graph,&self.group)?)
    }
    fn stat(&mut self,ino:u64)->Result<Stat>{
        self.with(Identity{uid:0,gid:0,groups:&[]},|view|view.direct_stat(ino))
    }
    fn read(&mut self,id:Identity<'_>,ino:u64,offset:u64,out:&mut [u8])->Result<usize>{
        out.fill(0);
        self.with(id,|view|view.direct_read(ino,offset,out))
    }
    fn list(&mut self,id:Identity<'_>,ino:u64)->Result<Vec<(String,u64)>>{
        self.with(id,|view|{
            let result=(||{
                view.check()?;
                let stat=view.inode(ino)?;view.anchor_access(stat,true)?;
                let mut names=Vec::new();
                view.storage.visit_dirents(&view.graph,view.key,ino,|child,name|{
                    if child==0{return Ok(true);}
                    let name=core::str::from_utf8(name).map_err(|_|Error::InvalidEnvelope)?;
                    names.try_reserve(1).map_err(|_|ViewError::Limit)?;
                    names.push((String::from(name),child));
                    Ok(true)
                })?;
                names.sort_unstable();
                Ok(names)
            })();
            view.finish(result)
        })
    }
    fn load(&mut self,id:Identity<'_>,path:&str,max:u64)->Result<Vec<u8>>{
        self.with(id,|view|{
            let result=(||{
                view.check()?;
                let found=walk(view,path)?;
                if found.stat.file_type!=layout::FT_FILE || !permissions::permits(view.identity,
                    found.stat.permissions,Access::READ.union(Access::EXECUTE)){
                    return Err(ViewError::Denied);
                }
                if found.stat.size==0 || found.stat.size>max{return Err(ViewError::Limit);}
                let size=usize::try_from(found.stat.size).map_err(|_|ViewError::Limit)?;
                let mut bytes=Vec::new();
                bytes.try_reserve_exact(size).map_err(|_|ViewError::Limit)?;
                bytes.resize(size,0);
                let n=view.storage.read_catalog_file(&mut *view.authority,&view.graph,view.key,
                    found.ino,0,&mut bytes)?;
                if n!=size{return Err(Error::Authentication.into());}
                Ok(bytes)
            })();
            view.finish(result)
        })
    }
    fn locate(&mut self,id:Identity<'_>,ino:u64,hint:&str)->Result<String>{
        let same=|found:Found|(found.ino==ino && found.stat.file_type==layout::FT_DIR).then_some(found.path);
        match self.lookup(id,hint){
            Ok(found)=>if let Some(path)=same(found){return Ok(path);},
            Err(e @ ViewError::Storage(_))=>return Err(e),
            Err(_)=>{},
        }
        // Renamed, or no longer there. Follow the names upwards once.
        let path=self.plan(id,|view|{
            let items=view.storage.collect_catalog_items(&view.graph,view.key)?;
            let items=view.storage.group.over(items)?;
            let mut names:Vec<&str>=Vec::new();
            let mut at=ino;
            while at!=layout::ROOT_INODE{
                // The verified catalog has no cycle, but never rely on it.
                if names.len()>MAX_PATH_BYTES/2{return Err(ViewError::Limit);}
                let (parent,name)=items.iter().find_map(|i|match &i.value{
                    Value::Dirent{child,name} if *child==at=>Some((i.key.inode,name)),_=>None,
                }).ok_or(ViewError::NotFound)?;
                names.push(core::str::from_utf8(name).map_err(|_|Error::InvalidEnvelope)?);
                at=parent;
            }
            let mut path=String::new();
            for name in names.iter().rev(){path.push('/');path.push_str(name);}
            if path.is_empty(){path.push('/');}
            Ok(path)
        })?;
        same(self.lookup(id,&path)?).ok_or(ViewError::NotFound)
    }

    fn create(&mut self,id:Identity<'_>,path:&str,mode:u16,directory:bool,now:u64)->Result<u64>{
        let (parent,name,permissions,ino)=self.plan(id,|view|{
            let at=place(view,path)?;
            if occupant(view,&at)?.is_some(){return Err(ViewError::Exists);}
            let permissions=permissions::creation_permissions(id,at.stat.permissions,mode,0,directory)
                .ok_or(ViewError::Denied)?;
            let next=view.storage.group.next_inode().or(view.graph.next_inode());
            Ok((at.dir,at.name,permissions,next.ok_or(Error::Authentication)?))
        })?;
        let file_type=if directory{layout::FT_DIR}else{layout::FT_FILE};
        self.commit(Edit::Create{parent,name,file_type,permissions,target:""},now)?;
        Ok(ino)
    }
    fn symlink(&mut self,id:Identity<'_>,target:&str,path:&str,now:u64)->Result<()>{
        if target.is_empty() || target.len()>layout::SYMLINK_MAX || target.as_bytes().contains(&0){
            return Err(ViewError::InvalidPath);
        }
        let (parent,name,permissions)=self.plan(id,|view|{
            let at=place(view,path)?;
            if occupant(view,&at)?.is_some(){return Err(ViewError::Exists);}
            let permissions=permissions::creation_permissions(id,at.stat.permissions,0o666,0,false)
                .ok_or(ViewError::Denied)?;
            Ok((at.dir,at.name,layout::InodePermissions{mode:0o777,..permissions}))
        })?;
        self.commit(Edit::Create{parent,name,file_type:layout::FT_SYMLINK,permissions,target},now)
    }
    fn remove(&mut self,id:Identity<'_>,path:&str,kind:Option<u8>,now:u64)->Result<()>{
        let (parent,name)=self.plan(id,|view|{
            let at=place(view,path)?;
            let (_,victim)=occupant(view,&at)?.ok_or(ViewError::NotFound)?;
            let as_kind=if victim.file_type==layout::FT_SYMLINK{layout::FT_FILE}else{victim.file_type};
            if kind.is_some_and(|k|k!=as_kind){
                return Err(if victim.file_type==layout::FT_DIR{ViewError::NotFile}else{ViewError::NotDirectory});
            }
            removable(view,&at,victim)?;
            Ok((at.dir,at.name))
        })?;
        self.commit(Edit::Remove{parent,name},now)
    }
    fn rename(&mut self,id:Identity<'_>,from:&str,to:&str,now:u64)->Result<()>{
        let edit=self.plan(id,|view|{
            let (old,new)=(place(view,from)?,place(view,to)?);
            let (source,stat)=occupant(view,&old)?.ok_or(ViewError::NotFound)?;
            removable(view,&old,stat)?;
            // A directory cannot end up below itself.
            if new.above.contains(&source){return Err(ViewError::InvalidPath);}
            let victim=occupant(view,&new)?;
            if let Some((ino,other))=victim{
                // Two names of the same file: nothing to do.
                if ino==source{return Ok(None);}
                match (stat.file_type==layout::FT_DIR,other.file_type==layout::FT_DIR){
                    (true,false)=>return Err(ViewError::NotDirectory),
                    (false,true)=>return Err(ViewError::NotFile),
                    _=>{},
                }
                removable(view,&new,other)?;
            }
            Ok(Some(Edit::Rename{from:(old.dir,old.name),to:(new.dir,new.name),replace:victim.is_some()}))
        })?;
        match edit{Some(edit)=>self.commit(edit,now),None=>Ok(())}
    }
    fn link(&mut self,id:Identity<'_>,from:&str,to:&str,now:u64)->Result<()>{
        let edit=self.plan(id,|view|{
            let found=walk(view,from)?;
            if found.stat.file_type!=layout::FT_FILE{return Err(ViewError::NotFile);}
            owned(id,found.stat)?;
            let at=place(view,to)?;
            if occupant(view,&at)?.is_some(){return Err(ViewError::Exists);}
            Ok(Edit::Link{ino:found.ino,parent:at.dir,name:at.name})
        })?;
        self.commit(edit,now)
    }
    fn chmod(&mut self,id:Identity<'_>,path:&str,mode:u16)->Result<()>{
        let found=self.lookup(id,path)?;
        let old=found.stat.permissions;
        if !permissions::permits_chmod(id,old,mode){return Err(ViewError::Denied);}
        if old.mode==mode{return Ok(());}
        self.commit(Edit::Attributes{ino:found.ino,mtime:None,
            permissions:Some(layout::InodePermissions{mode,..old})},0)
    }
    fn chown(&mut self,id:Identity<'_>,path:&str,uid:Option<u32>,gid:Option<u32>,admin:bool)->Result<()>{
        if uid==Some(u32::MAX) || gid==Some(u32::MAX){return Err(ViewError::InvalidPath);}
        let found=self.lookup(id,path)?;
        let old=found.stat.permissions;
        let new=layout::InodePermissions{uid:uid.unwrap_or(old.uid),gid:gid.unwrap_or(old.gid),
            mode:old.mode & !0o6000};
        if admin{
            if found.ino==layout::ROOT_INODE{return Err(ViewError::Denied);}
        }else{
            owned(id,found.stat)?;
            if new.uid!=old.uid || gid.is_some_and(|g|id.gid!=g && !id.groups.contains(&g)){
                return Err(ViewError::Denied);
            }
        }
        if (new.uid,new.gid)==(old.uid,old.gid){return Ok(());}
        self.commit(Edit::Attributes{ino:found.ino,permissions:Some(new),mtime:None},0)
    }
    fn utime(&mut self,id:Identity<'_>,path:&str,mtime:u64)->Result<()>{
        let found=self.lookup(id,path)?;
        owned(id,found.stat)?;
        if found.stat.mtime==mtime{return Ok(());}
        self.commit(Edit::Attributes{ino:found.ino,permissions:None,mtime:Some(mtime)},0)
    }
    fn write(&mut self,id:Identity<'_>,ino:u64,offset:Option<u64>,data:&[u8],now:u64)->Result<u64>{
        let stat=self.stat(ino)?;
        writable_file(id,stat)?;
        let offset=offset.unwrap_or(stat.size);
        let end=offset.checked_add(data.len() as u64).filter(|&end|end<=MAX_SIZE).ok_or(ViewError::NoSpace)?;
        if !data.is_empty(){self.commit(Edit::Write{ino,offset,data},now)?;}
        Ok(end)
    }
    fn resize(&mut self,id:Identity<'_>,ino:u64,size:u64,now:u64)->Result<()>{
        let stat=self.stat(ino)?;
        writable_file(id,stat)?;
        if size>MAX_SIZE{return Err(ViewError::NoSpace);}
        if size==stat.size{return Ok(());}
        self.commit(Edit::Resize{ino,size},now)
    }
}
