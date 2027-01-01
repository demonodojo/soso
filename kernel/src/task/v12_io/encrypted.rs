//! The same descriptors and paths, over the encrypted root. Read only and
//! without namespaces: every mutation is refused before reaching this file.
//! Nothing changes under the mount, so a directory keeps its path and its
//! inode for as long as the system runs.
use alloc::{string::String,sync::Arc,vec::Vec};
use sosofs::{layout::{FT_DIR,FT_FILE,InodeItem,InodePermissions},
    permissions::{permits,Access,DescriptorOwner,FileAccess,Identity}};
use soso_secrets::encrypted_storage::read_view::{Stat,ViewError,root::{Found,Root}};
use super::{abi,external_path,AtPath,Credentials,PathRequest,ReadLease,Scope,DIRECTORY_OPEN,NO_FLOCK};

const ELOOP:i64=40;
const MAX_PROGRAM:u64=16*1024*1024;
type Metadata=(u64,InodeItem,InodePermissions);

fn errno(e:ViewError)->i64{
    -match e{
        ViewError::Denied=>abi::EACCES,
        ViewError::InvalidPath=>abi::EINVAL,
        ViewError::NotFound|ViewError::Whiteout=>abi::ENOENT,
        ViewError::NotDirectory=>abi::ENOTDIR,
        ViewError::NotFile=>abi::EISDIR,
        ViewError::Symlink=>ELOOP,
        ViewError::Limit=>abi::ENOMEM,
        ViewError::Storage(_)=>abi::EIO,
    }
}
fn root<R>(f:impl FnOnce(&mut dyn Root)->Result<R,ViewError>)->Result<R,i64>{
    crate::drivers::encrypted_root::with(f).ok_or(-abi::EIO)?.map_err(errno)
}
fn metadata(ino:u64,stat:Stat)->Metadata{
    (ino,InodeItem{file_type:stat.file_type,_pad:[0;7],size:stat.size.into(),mtime:stat.mtime.into()},
        stat.permissions)
}
fn require(credentials:&Credentials,stat:Stat,access:Access)->Result<(),i64>{
    if permits(credentials.filesystem_identity(),stat.permissions,access){Ok(())}else{Err(-abi::EACCES)}
}
fn host_only(scope:Scope,namespace:u64)->Result<(),i64>{
    if scope.is_some() || namespace!=0{Err(-abi::EACCES)}else{Ok(())}
}
fn join(base:&str,tail:&str)->Result<String,i64>{
    if tail.is_empty() || tail.starts_with('/'){return Err(-abi::EINVAL);}
    let path=alloc::format!("{}/{}",base.trim_end_matches('/'),tail);
    if path.len()>4096{return Err(-abi::ENAMETOOLONG);}
    Ok(path)
}
fn absolute(request:PathRequest<'_>)->Result<String,i64>{
    match request{
        PathRequest::Absolute(path)=>Ok(String::from(path)),
        PathRequest::Relative{hint,tail,..}=>join(hint,tail),
    }
}
fn at(owner:DescriptorOwner,credentials:Credentials,path:AtPath<'_>)->Result<String,i64>{
    match path{
        AtPath::Request(path)=>absolute(path),
        AtPath::DirFd(lease,tail)=>lease.encrypted_base(owner,credentials).and_then(|base|join(base,tail)),
    }
}
fn find(credentials:&Credentials,path:&str)->Result<Found,i64>{
    root(|r|r.lookup(credentials.filesystem_identity(),path))
}
fn directory(credentials:&Credentials,path:&str)->Result<Found,i64>{
    let found=find(credentials,path)?;
    if found.stat.file_type!=FT_DIR{return Err(-abi::ENOTDIR);}
    require(credentials,found.stat,Access::SEARCH)?;
    Ok(found)
}

pub(super) fn open(path:AtPath<'_>,flags:u64,owner:DescriptorOwner,credentials:Credentials,scope:Scope)
    ->Result<Arc<ReadLease>,i64>{
    host_only(scope,owner.namespace)?;
    let found=find(&credentials,&at(owner,credentials,path)?)?;
    let (mode,access)=match found.stat.file_type{
        FT_DIR=>(FileAccess::Directory,Access::LIST_DIRECTORY),
        FT_FILE if flags==DIRECTORY_OPEN=>return Err(-abi::ENOTDIR),
        FT_FILE=>(FileAccess::Read,Access::READ),
        _=>return Err(-ELOOP),
    };
    require(&credentials,found.stat,access)?;
    Ok(Arc::new(ReadLease{owner,credentials,id:found.ino,mode,
        directory_path:(mode==FileAccess::Directory).then_some(found.path),
        scope:None,overlay_directory:false,model:false,encrypted:true,flock_ino:NO_FLOCK}))
}
pub(super) fn load(path:PathRequest<'_>,credentials:Credentials,scope:Scope)->Result<Vec<u8>,i64>{
    host_only(scope,0)?;
    let path=absolute(path)?;
    root(|r|r.load(credentials.filesystem_identity(),&path,MAX_PROGRAM))
}
pub(super) fn load_on_path(name:&str,search:&str,credentials:Credentials,scope:Scope,
    cwd:Option<(u64,&str)>)->Result<Vec<u8>,i64>{
    host_only(scope,0)?;
    let base=cwd.map_or("/",|(_,hint)|hint);
    let mut denied=false;
    for (index,dir) in search.split(':').enumerate(){
        if index>=64{return Err(-abi::EINVAL);}
        let dir=if dir.starts_with('/'){String::from(dir)}
            else if dir.is_empty(){String::from(base)}else{join(base,dir)?};
        let path=join(&dir,name)?;
        match load(PathRequest::Absolute(&path),credentials,None){
            Err(e) if e==-abi::ENOENT || e==-abi::ENOTDIR=>{},
            Err(e) if e==-abi::EACCES=>denied=true,
            result=>return result,
        }
    }
    Err(if denied{-abi::EACCES}else{-abi::ENOENT})
}
pub(super) fn directory_path(path:PathRequest<'_>,credentials:Credentials,scope:Scope)
    ->Result<(u64,String),i64>{
    host_only(scope,0)?;
    let found=directory(&credentials,&absolute(path)?)?;
    Ok((found.ino,external_path(found.path)))
}
pub(super) fn cwd_path(ino:u64,hint:&str,credentials:Credentials,scope:Scope)->Result<String,i64>{
    host_only(scope,0)?;
    let found=directory(&credentials,hint)?;
    if found.ino!=ino{return Err(-abi::EACCES);}
    Ok(external_path(found.path))
}
pub(super) fn access(path:AtPath<'_>,mode:u64,owner:DescriptorOwner,credentials:Credentials,scope:Scope)
    ->Result<u64,i64>{
    host_only(scope,owner.namespace)?;
    let found=find(&credentials,&at(owner,credentials,path)?)?;
    if mode&2!=0{return Err(-abi::EROFS);}
    if mode&4!=0{require(&credentials,found.stat,Access::READ)?;}
    if mode&1!=0{require(&credentials,found.stat,Access::EXECUTE)?;}
    Ok(0)
}
pub(super) fn path_metadata(path:AtPath<'_>,owner:DescriptorOwner,credentials:Credentials,scope:Scope)
    ->Result<Metadata,i64>{
    host_only(scope,owner.namespace)?;
    let found=find(&credentials,&at(owner,credentials,path)?)?;
    require(&credentials,found.stat,Access::READ)?;
    Ok(metadata(found.ino,found.stat))
}
/// Symbolic links are not served yet: `lookup` has already refused one.
pub(super) fn readlink(path:AtPath<'_>,owner:DescriptorOwner,credentials:Credentials,scope:Scope)
    ->Result<String,i64>{
    host_only(scope,owner.namespace)?;
    find(&credentials,&at(owner,credentials,path)?)?;
    Err(-abi::EINVAL)
}

impl ReadLease{
    pub(super) fn check_encrypted(&self,owner:DescriptorOwner,credentials:Credentials)->Result<(),i64>{
        if !self.encrypted || owner!=self.owner || owner.namespace!=0 || credentials!=self.credentials{
            return Err(-abi::EACCES);
        }
        Ok(())
    }
    fn encrypted_base(&self,owner:DescriptorOwner,credentials:Credentials)->Result<&str,i64>{
        self.check_encrypted(owner,credentials)?;
        self.directory_path.as_deref().ok_or(-abi::ENOTDIR)
    }
    pub(super) fn encrypted_read(&self,owner:DescriptorOwner,credentials:Credentials,offset:usize,
        out:&mut [u8])->Result<usize,i64>{
        self.check_encrypted(owner,credentials)?;
        root(|r|r.read(credentials.filesystem_identity(),self.id,offset as u64,out))
    }
    pub(super) fn encrypted_metadata(&self,owner:DescriptorOwner,credentials:Credentials)
        ->Result<Metadata,i64>{
        self.check_encrypted(owner,credentials)?;
        Ok(metadata(self.id,root(|r|r.stat(self.id))?))
    }
    pub(super) fn encrypted_page(&self,owner:DescriptorOwner,credentials:Credentials,skip:usize,
        max:usize,posix:bool)->Result<Vec<(String,u64,u8)>,i64>{
        let path=self.encrypted_base(owner,credentials)?;
        if max==0 || max>64{return Err(-abi::EINVAL);}
        let id:Identity<'_>=credentials.filesystem_identity();
        root(|r|{
            let mut page=Vec::new();
            page.try_reserve_exact(max).map_err(|_|ViewError::Limit)?;
            let dots=if posix{2}else{0};
            if posix && skip==0{page.push((String::from("."),self.id,FT_DIR));}
            if posix && skip<2 && page.len()<max{
                let parent=r.lookup(id,&alloc::format!("{path}/.."))?;
                page.push((String::from(".."),parent.ino,FT_DIR));
            }
            let left=max-page.len();
            for (name,ino) in r.list(id,self.id)?.into_iter().skip(skip.saturating_sub(dots)).take(left){
                let kind=r.stat(ino)?.file_type;
                page.push((name,ino,kind));
            }
            Ok(page)
        })
    }
    pub(super) fn encrypted_delegate(&self,owner:DescriptorOwner,credentials:Credentials,
        target:DescriptorOwner,target_credentials:Credentials)->Result<Arc<Self>,i64>{
        self.check_encrypted(owner,credentials)?;
        host_only(None,target.namespace)?;
        // The new owner needs the same right on its own account.
        require(&target_credentials,root(|r|r.stat(self.id))?,
            if self.directory(){Access::LIST_DIRECTORY}else{Access::READ})?;
        Ok(Arc::new(Self{owner:target,credentials:target_credentials,id:self.id,mode:self.mode,
            directory_path:self.directory_path.clone(),scope:None,overlay_directory:false,model:false,
            encrypted:true,flock_ino:NO_FLOCK}))
    }
    pub(super) fn encrypted_chdir(&self,owner:DescriptorOwner,credentials:Credentials)
        ->Result<(u64,String),i64>{
        let found=directory(&credentials,self.encrypted_base(owner,credentials)?)?;
        Ok((found.ino,external_path(found.path)))
    }
}
