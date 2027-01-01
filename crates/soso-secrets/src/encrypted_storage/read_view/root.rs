//! The whole catalog as the read-only root of a running system. One verified
//! mount serves every task: each call brings the identity of its caller, and
//! permissions are checked again on every call.
//!
//! Inode numbers leave this module because the kernel keeps them in its own
//! descriptors. They must never be accepted from user space. Nothing changes
//! under a mounted root, so a number and a path keep naming the same object.
//!
//! Every block is still opened against the digests verified at the mount, so
//! a disk that changes is caught by the read itself. The root authority only
//! tells whether a newer root was selected elsewhere. Asking it costs several
//! TPM commands, so it is asked at the mount and on every `recheck`, and the
//! caller decides how old that answer may be.
use super::*;

pub struct Found{
    pub ino:u64,
    pub stat:Stat,
    /// Absolute, without `.`, `..` or repeated separators.
    pub path:String,
}

/// Object safe: the kernel does not know the device nor the root authority.
pub trait Root{
    /// Requires SEARCH on every directory crossed and nothing on the result.
    /// `..` stops at the root. Symbolic links are refused, not followed.
    fn lookup(&mut self,id:Identity<'_>,path:&str)->Result<Found>;
    fn stat(&mut self,ino:u64)->Result<Stat>;
    /// Requires READ. The output is cleared on failure.
    fn read(&mut self,id:Identity<'_>,ino:u64,offset:u64,out:&mut [u8])->Result<usize>;
    /// Names and inodes in lexical order. Requires LIST_DIRECTORY.
    fn list(&mut self,id:Identity<'_>,ino:u64)->Result<Vec<(String,u64)>>;
    /// Ask the root authority again. A failure closes the mount for good.
    fn recheck(&mut self)->Result<()>;
    /// A whole program. Requires READ and EXECUTE.
    fn load(&mut self,id:Identity<'_>,path:&str,max:u64)->Result<Vec<u8>>;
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
}
impl<'s,'d,D:BlockDevice,A:RootAuthority> RootView<'s,'d,D,A>{
    pub fn open(storage:&'s mut Storage<'d,D>,authority:&'s mut A,key:&'s DataKey,max_slots:u64)
        ->Result<Self>{
        let ReadView{storage,authority,key,graph,..}=ReadView::open(storage,authority,key,
            Identity{uid:0,gid:0,groups:&[]},layout::ROOT_INODE,max_slots)?;
        Ok(Self{storage,authority,key,graph:Some(graph)})
    }
    fn with<T>(&mut self,identity:Identity<'_>,
        f:impl FnOnce(&mut ReadView<'_,'d,'_,D,Confirmed>)->Result<T>)->Result<T>{
        let graph=self.graph.take().ok_or(ViewError::Storage(Error::Authentication))?;
        // The pin that the mount and every recheck compared with the authority.
        let mut confirmed=Confirmed(self.storage.active_pin);
        let mut view=ReadView{storage:&mut *self.storage,authority:&mut confirmed,key:self.key,
            graph,identity,root:layout::ROOT_INODE,mounts:Vec::new()};
        let result=f(&mut view);
        self.graph=Some(view.graph);
        // There is no lower layer that a whiteout could hide here.
        result.map_err(|e|if e==ViewError::Whiteout{ViewError::NotFound}else{e})
    }
}

fn walk<D:BlockDevice,A:RootAuthority>(view:&mut ReadView<'_,'_,'_,D,A>,path:&str)->Result<Found>{
    if !path.starts_with('/') || path.len()>MAX_PATH_BYTES || path.as_bytes().contains(&0){
        return Err(ViewError::InvalidPath);
    }
    let mut crossed:Vec<(u64,&str)>=Vec::new();
    let mut ino=layout::ROOT_INODE;
    let mut stat=view.inode(ino)?;
    for part in path.split('/'){
        // Also for `.` and for what follows a final separator.
        if stat.file_type!=layout::FT_DIR{return Err(ViewError::NotDirectory);}
        match part{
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
                (ino,stat)=view.child(ino,name)?;
                crossed.try_reserve(1).map_err(|_|ViewError::Limit)?;
                crossed.push((ino,name));
            },
        }
    }
    let mut canonical=String::new();
    for (_,name) in &crossed{canonical.push('/');canonical.push_str(name);}
    if canonical.is_empty(){canonical.push('/');}
    Ok(Found{ino,stat,path:canonical})
}

impl<D:BlockDevice,A:RootAuthority> Root for RootView<'_,'_,D,A>{
    fn lookup(&mut self,id:Identity<'_>,path:&str)->Result<Found>{
        self.with(id,|view|{
            let result=(||{view.check()?;walk(view,path)})();
            view.finish(result)
        })
    }
    fn recheck(&mut self)->Result<()>{
        let graph=self.graph.as_ref().ok_or(ViewError::Storage(Error::Authentication))?;
        let result=self.storage.check_catalog(self.authority,graph,self.key);
        if result.is_err(){self.storage.fenced=true;}
        Ok(result?)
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
}
