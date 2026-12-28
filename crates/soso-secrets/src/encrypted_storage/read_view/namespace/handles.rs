//! Read-only descriptor adapter over a sealed, pinned namespace.
//! A trusted VFS must obtain TaskOwner from its scheduler, not from
//! userspace arguments, and destroy this table on task exit/exec or
//! credential change. No fork/dup/transfer, writes or concurrent I/O.
//! The table owns the namespace and its exclusive volume leases.
use super::*;

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct TaskOwner{
    pub pid:u64,
    pub space:u64,
}
impl TaskOwner{
    fn valid(self)->bool{self.pid!=0 && self.space!=0}
}

/// Opaque session-relative token. Not an inode, address or credential.
/// The owner check remains mandatory even if a token is disclosed.
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct Handle{
    pub session:[u8;16],
    pub serial:u64,
}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum HandleError{Owner,InvalidHandle,WrongKind,Revoked,Limit,View(ViewError)}
impl From<ViewError> for HandleError{
    fn from(e:ViewError)->Self{Self::View(e)}
}
type HResult<T>=core::result::Result<T,HandleError>;

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum Kind{File,Directory}
struct Entry{serial:u64,path:String,anchor:Option<NamespaceAnchor>,kind:Kind,cursor:u64,dir_cursor:Option<String>}

pub struct Table<'a>{
    namespace:Namespace<'a>,
    owner:TaskOwner,
    session:[u8;16],
    next:u64,
    entries:Vec<Entry>,
    limit:usize,
    revoked:bool,
}
impl<'a> Table<'a>{
    /// Only a sealed namespace can be installed. Fresh entropy separates
    /// tokens across tables, and serials are never reused within a table.
    pub fn new(mut namespace:Namespace<'a>,owner:TaskOwner,limit:usize)->HResult<Self>{
        if !owner.valid(){return Err(HandleError::Owner);}
        if limit==0{return Err(HandleError::Limit);}
        namespace.ready()?;
        let mut session=[0;16];
        crate::random(&mut session).map_err(|e|HandleError::View(ViewError::Storage(e)))?;
        Ok(Self{namespace,owner,session,next:1,entries:Vec::new(),limit,revoked:false})
    }

    fn owner(&self,owner:TaskOwner)->HResult<()>{
        if owner!=self.owner{return Err(HandleError::Owner);}
        Ok(())
    }
    /// Called by the trusted scheduler adapter before dispatch. Credentials
    /// are compared to those of the pinned namespace, not to arguments
    /// from a userspace descriptor operation. A change revokes the table.
    pub fn validate_identity(&mut self,owner:TaskOwner,identity:Identity<'_>)->HResult<()>{
        self.check(owner)?;
        if !same_identity(self.namespace.mounts[0].catalog.identity(),identity){
            self.revoke();
            return Err(ViewError::Denied.into());
        }
        Ok(())
    }
    fn check(&mut self,owner:TaskOwner)->HResult<()>{
        self.owner(owner)?;
        if self.revoked{return Err(HandleError::Revoked);}
        if let Err(e)=self.namespace.ready(){
            self.revoke();
            return Err(e.into());
        }
        Ok(())
    }
    fn finish<T>(&mut self,result:Result<T>)->HResult<T>{
        if matches!(&result,Err(ViewError::Storage(_))){
            self.revoke();
        }
        result.map_err(Into::into)
    }
    fn index(&self,handle:Handle)->HResult<usize>{
        if handle.session!=self.session || handle.serial==0{return Err(HandleError::InvalidHandle);}
        self.entries.iter().position(|e|e.serial==handle.serial).ok_or(HandleError::InvalidHandle)
    }
    fn kind(&self,index:usize,kind:Kind)->HResult<()>{
        if self.entries[index].kind!=kind{return Err(HandleError::WrongKind);}
        Ok(())
    }
    fn insert(&mut self,path:String,anchor:Option<NamespaceAnchor>,kind:Kind)->HResult<Handle>{
        if self.entries.len()>=self.limit{return Err(HandleError::Limit);}
        let serial=self.next;
        self.next=serial.checked_add(1).ok_or(HandleError::Limit)?;
        self.entries.try_reserve(1).map_err(|_|HandleError::Limit)?;
        self.entries.push(Entry{serial,path,anchor,kind,cursor:0,dir_cursor:None});
        Ok(Handle{session:self.session,serial})
    }
    fn validate_path(path:&str)->HResult<()>{
        if components(path)?.any(|p|p==".socker-ocultos"){
            return Err(ViewError::InvalidPath.into());
        }
        Ok(())
    }
    pub fn open(&mut self,owner:TaskOwner,path:&str,kind:Kind)->HResult<Handle>{
        self.check(owner)?;
        Self::validate_path(path)?;
        if self.entries.len()>=self.limit{return Err(HandleError::Limit);}
        let anchor=self.namespace.direct_anchor(path,kind==Kind::Directory);
        if let Some(ino)=self.finish(anchor)?{
            return self.insert(String::new(),Some(ino),kind);
        }
        let result=match kind{
            // A zero-length read still resolves the path, checks regular
            // file type, READ permission and the independent root pins.
            Kind::File=>self.namespace.read(path,0,&mut []).map(|_|()),
            // A directory handle supports listing AND relative lookup.
            Kind::Directory=>self.namespace.listable_directory(path),
        };
        self.finish(result)?;
        self.insert(String::from(path),None,kind)
    }

    /// Strict relative lookup. No absolute path, dot or dot-dot, even
    /// when a caller already owns a directory handle.
    pub fn open_at(&mut self,owner:TaskOwner,directory:Handle,relative_path:&str,kind:Kind)
        ->HResult<Handle>
    {
        self.check(owner)?;
        let i=self.index(directory)?;
        self.kind(i,Kind::Directory)?;
        if relative_path.is_empty() || relative_path.starts_with('/') ||
            relative_path.len()>MAX_PATH_BYTES{return Err(ViewError::InvalidPath.into());}
        if self.entries.len()>=self.limit{return Err(HandleError::Limit);}
        if let Some(ino)=self.entries[i].anchor.as_ref(){
            let result=self.namespace.direct_relative(ino,relative_path,kind==Kind::Directory);
            let anchor=self.finish(result)?;
            return self.insert(String::new(),Some(anchor),kind);
        }
        let result=self.namespace.searchable_directory(&self.entries[i].path);
        self.finish(result)?;
        let base=&self.entries[i].path;
        let sep=if base=="/"{""}else{"/"};
        let len=base.len().checked_add(sep.len()).and_then(|n|n.checked_add(relative_path.len()))
            .ok_or(HandleError::Limit)?;
        if len>MAX_PATH_BYTES{return Err(ViewError::InvalidPath.into());}
        let mut path=String::new();
        path.try_reserve_exact(len).map_err(|_|HandleError::Limit)?;
        path.push_str(base);path.push_str(sep);path.push_str(relative_path);
        self.open(owner,&path,kind)
    }

    pub fn stat(&mut self,owner:TaskOwner,handle:Handle)->HResult<Stat>{
        self.check(owner)?;
        let i=self.index(handle)?;
        let result=if let Some(ino)=self.entries[i].anchor.as_ref(){
            self.namespace.with_direct(ino,|catalog,anchor|catalog.direct_stat(anchor))
        }else{self.namespace.stat(&self.entries[i].path)};
        self.finish(result)
    }
    pub fn pread(&mut self,owner:TaskOwner,handle:Handle,offset:u64,out:&mut [u8])->HResult<usize>{
        out.fill(0);
        let result=(||{
            self.check(owner)?;
            let i=self.index(handle)?;
            self.kind(i,Kind::File)?;
            let result=if let Some(ino)=self.entries[i].anchor.as_ref(){
                self.namespace.with_direct(ino,|catalog,anchor|catalog.direct_read(anchor,offset,out))
            }else{self.namespace.read(&self.entries[i].path,offset,out)};
            self.finish(result)
        })();
        if result.is_err(){out.fill(0);}
        result
    }
    pub fn read(&mut self,owner:TaskOwner,handle:Handle,out:&mut [u8])->HResult<usize>{
        out.fill(0);
        let result=(||{
            self.check(owner)?;
            let i=self.index(handle)?;
            self.kind(i,Kind::File)?;
            let offset=self.entries[i].cursor;
            let result=if let Some(ino)=self.entries[i].anchor.as_ref(){
                self.namespace.with_direct(ino,|catalog,anchor|catalog.direct_read(anchor,offset,out))
            }else{self.namespace.read(&self.entries[i].path,offset,out)};
            let n=self.finish(result)?;
            self.entries[i].cursor=offset.checked_add(n as u64).ok_or(HandleError::Limit)?;
            Ok(n)
        })();
        if result.is_err(){out.fill(0);}
        result
    }
    pub fn seek(&mut self,owner:TaskOwner,handle:Handle,offset:u64)->HResult<u64>{
        self.check(owner)?;
        let i=self.index(handle)?;
        self.kind(i,Kind::File)?;
        self.entries[i].cursor=offset;
        Ok(offset)
    }

    /// Keep only the last returned name, not a cached directory.
    /// A sealed namespace makes the lexical cursor stable.
    pub fn read_dir(&mut self,owner:TaskOwner,handle:Handle)->HResult<Option<String>>{
        self.check(owner)?;
        let i=self.index(handle)?;
        self.kind(i,Kind::Directory)?;
        let result=if let Some(ino)=self.entries[i].anchor.as_ref(){
            self.namespace.direct_next_name(ino,self.entries[i].dir_cursor.as_deref())
        }else{self.namespace.next_name(&self.entries[i].path,self.entries[i].dir_cursor.as_deref())};
        let next=self.finish(result)?;
        if let Some(name)=&next{
            let mut cursor=String::new();
            cursor.try_reserve_exact(name.len()).map_err(|_|HandleError::Limit)?;
            cursor.push_str(name);
            self.entries[i].dir_cursor=Some(cursor);
        }
        Ok(next)
    }
    pub fn rewind_dir(&mut self,owner:TaskOwner,handle:Handle)->HResult<()>{
        self.check(owner)?;
        let i=self.index(handle)?;
        self.kind(i,Kind::Directory)?;
        self.entries[i].dir_cursor=None;
        Ok(())
    }
    /// Close does not depend on a functioning authority. Cleanup cannot
    /// become impossible after device failure, but ownership still holds.
    pub fn close(&mut self,owner:TaskOwner,handle:Handle)->HResult<()>{
        self.owner(owner)?;
        let i=self.index(handle)?;
        self.entries.swap_remove(i);
        Ok(())
    }
    /// Trusted teardown/revocation. Drop the table to release all
    /// namespace borrows; revoked tables cannot be reactivated.
    pub fn revoke(&mut self){
        self.entries.clear();
        self.revoked=true;
    }
}
