//! The same descriptors and paths, over the encrypted root, without
//! namespaces. A path is resolved and used in one turn on
//! the mount, so nothing can be renamed in between. Every change is visible
//! when the call returns and durable after `fsync` or a few seconds later.
use alloc::{string::String,sync::Arc,vec::Vec};
use sosofs::{layout::{FT_DIR,FT_FILE,FT_SYMLINK,InodeItem,InodePermissions},
    permissions::{permits,Access,DescriptorOwner,FileAccess,Identity}};
use soso_secrets::encrypted_storage::read_view::{Stat,ViewError,root::{Found,Root}};
use super::{abi,external_path,AtPath,Credentials,PathMutation,PathRequest,ReadLease,Scope,
    DIRECTORY_OPEN,NO_FLOCK};

const ELOOP:i64=40;
const MAX_PROGRAM:u64=16*1024*1024;
const UMASK:u16=0o077;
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
        ViewError::Exists=>abi::EEXIST,
        ViewError::NotEmpty=>abi::ENOTEMPTY,
        ViewError::NoSpace=>abi::ENOSPC,
        ViewError::Storage(_)=>abi::EIO,
    }
}
/// One turn on the mount.
fn turn<R>(f:impl FnOnce(&mut dyn Root)->Result<R,i64>)->Result<R,i64>{
    crate::drivers::encrypted_root::with(f).ok_or(-abi::EIO)?
}
fn root<R>(f:impl FnOnce(&mut dyn Root)->Result<R,ViewError>)->Result<R,i64>{
    turn(|r|f(r).map_err(errno))
}
/// A turn that may change the root.
fn change<R>(f:impl FnOnce(&mut dyn Root)->Result<R,i64>)->Result<R,i64>{
    #[cfg(feature="v12-test-encrypted-root")]
    {crate::drivers::encrypted_root::cost::change(||turn(f))}
    #[cfg(not(feature="v12-test-encrypted-root"))]
    {turn(f)}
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
/// A relative path starts at a directory, wherever that one is by now.
fn absolute(r:&mut dyn Root,credentials:&Credentials,request:PathRequest<'_>)->Result<String,i64>{
    match request{
        PathRequest::Absolute(path)=>Ok(String::from(path)),
        PathRequest::Relative{ino,hint,tail}=>
            join(&r.locate(credentials.filesystem_identity(),ino,hint).map_err(errno)?,tail),
    }
}
fn at(r:&mut dyn Root,owner:DescriptorOwner,credentials:&Credentials,path:AtPath<'_>)->Result<String,i64>{
    match path{
        AtPath::Request(path)=>absolute(r,credentials,path),
        AtPath::DirFd(lease,tail)=>{
            let hint=lease.encrypted_base(owner,*credentials)?;
            absolute(r,credentials,PathRequest::Relative{ino:lease.id,hint,tail})
        },
    }
}
/// `follow`: also a symbolic link in the last place.
fn find(owner:DescriptorOwner,credentials:&Credentials,path:AtPath<'_>,follow:bool)->Result<Found,i64>{
    turn(|r|{
        let path=at(r,owner,credentials,path)?;
        seek(r,credentials.filesystem_identity(),&path,follow).map_err(errno)
    })
}
fn seek(r:&mut dyn Root,id:Identity<'_>,path:&str,follow:bool)->Result<Found,ViewError>{
    if follow{r.lookup(id,path)}else{r.entry(id,path)}
}
fn directory(credentials:&Credentials,path:PathRequest<'_>)->Result<Found,i64>{
    let found=turn(|r|{
        let path=absolute(r,credentials,path)?;
        r.lookup(credentials.filesystem_identity(),&path).map_err(errno)
    })?;
    if found.stat.file_type!=FT_DIR{return Err(-abi::ENOTDIR);}
    require(credentials,found.stat,Access::SEARCH)?;
    Ok(found)
}

pub(super) fn open(path:AtPath<'_>,flags:u64,nofollow:bool,owner:DescriptorOwner,
    credentials:Credentials,scope:Scope)->Result<Arc<ReadLease>,i64>{
    host_only(scope,owner.namespace)?;
    let found=find(owner,&credentials,path,!nofollow)?;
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
/// What a descriptor of this kind needs on its file.
fn rights(mode:FileAccess)->Access{
    match mode{
        FileAccess::Directory=>Access::LIST_DIRECTORY,
        FileAccess::Read=>Access::READ,
        FileAccess::Execute=>Access::EXECUTE,
        FileAccess::Write|FileAccess::WritePositioned=>Access::WRITE,
        FileAccess::ReadWrite|FileAccess::ReadWriteAppend=>Access::READ.union(Access::WRITE),
    }
}
/// Open for writing, perhaps creating or emptying the file.
pub(super) fn open_writable(path:AtPath<'_>,mode:FileAccess,flags:u64,requested:u16,nofollow:bool,
    owner:DescriptorOwner,credentials:Credentials,scope:Scope)->Result<Arc<ReadLease>,i64>{
    host_only(scope,owner.namespace)?;
    let id=credentials.filesystem_identity();
    let now=crate::time::wall_secs();
    let ino=change(|r|{
        let path=at(r,owner,&credentials,path)?;
        // Exclusive creation does not look behind a link, only at its name.
        let found=match seek(r,id,&path,!nofollow && flags&abi::O_EXCL==0){
            Err(ViewError::NotFound) if flags&abi::O_CREAT!=0=>
                return r.create(id,&path,requested & !UMASK,false,now).map_err(errno),
            found=>found.map_err(errno)?,
        };
        if flags&abi::O_EXCL!=0{return Err(-abi::EEXIST);}
        if found.stat.file_type==FT_SYMLINK{return Err(-ELOOP);}
        if found.stat.file_type!=FT_FILE{return Err(-abi::EISDIR);}
        require(&credentials,found.stat,rights(mode))?;
        if flags&abi::O_TRUNC!=0{r.resize(id,found.ino,0,now).map_err(errno)?;}
        Ok(found.ino)
    })?;
    Ok(Arc::new(ReadLease{owner,credentials,id:ino,mode,directory_path:None,
        scope:None,overlay_directory:false,model:false,encrypted:true,flock_ino:NO_FLOCK}))
}
pub(super) fn mutate(path:AtPath<'_>,op:impl for<'a> FnOnce(&'a str)->PathMutation<'a>,
    owner:DescriptorOwner,credentials:Credentials,scope:Scope)->Result<u64,i64>{
    host_only(scope,owner.namespace)?;
    change(|r|{
        let path=at(r,owner,&credentials,path)?;
        apply(r,&credentials,op(&path))
    })
}
pub(super) fn symlink(path:AtPath<'_>,target:&str,owner:DescriptorOwner,credentials:Credentials,
    scope:Scope)->Result<u64,i64>{
    host_only(scope,owner.namespace)?;
    change(|r|{
        let path=at(r,owner,&credentials,path)?;
        apply(r,&credentials,PathMutation::Symlink(&path,target))
    })
}
pub(super) fn mutate_pair(old:AtPath<'_>,new:AtPath<'_>,link:bool,
    owner:DescriptorOwner,credentials:Credentials,scope:Scope)->Result<u64,i64>{
    host_only(scope,owner.namespace)?;
    change(|r|{
        let old=at(r,owner,&credentials,old)?;
        let new=at(r,owner,&credentials,new)?;
        apply(r,&credentials,if link{PathMutation::Link(&old,&new)}else{PathMutation::Rename(&old,&new)})
    })
}
fn apply(r:&mut dyn Root,credentials:&Credentials,op:PathMutation<'_>)->Result<u64,i64>{
    let id=credentials.filesystem_identity();
    let now=crate::time::wall_secs();
    match op{
        PathMutation::Mkdir(path,mode)=>r.create(id,path,mode & !UMASK,true,now).map(|_|()),
        PathMutation::RemoveEntry(path)=>r.remove(id,path,None,now),
        PathMutation::Unlink(path)=>r.remove(id,path,Some(FT_FILE),now),
        PathMutation::Rmdir(path)=>r.remove(id,path,Some(FT_DIR),now),
        PathMutation::Chmod(path,mode)=>r.chmod(id,path,mode),
        PathMutation::Utime(path,mtime)=>r.utime(id,path,mtime),
        PathMutation::Chown(path,uid,gid)=>r.chown(id,path,uid,gid,false),
        PathMutation::ChownAdmin(path,uid,gid)=>{
            if !credentials.allows(0,super::super::credentials::Capability::UserAdmin){return Err(-abi::EPERM);}
            r.chown(id,path,uid,gid,true)
        },
        PathMutation::Rename(old,new)=>r.rename(id,old,new,now),
        PathMutation::Link(old,new)=>r.link(id,old,new,now),
        PathMutation::Symlink(path,target)=>r.symlink(id,target,path,now),
        PathMutation::Truncate(path,len)=>r.lookup(id,path).and_then(|f|r.resize(id,f.ino,len,now)),
    }.map_err(errno)?;
    Ok(0)
}
pub(super) fn space()->Option<(u64,u64)>{root(|r|r.space()).ok()}
const KERNEL:Identity<'static>=Identity{uid:0,gid:0,groups:&[]};
/// Nobody else could have put it there or changed it.
fn trusted(stat:&Stat)->bool{stat.permissions.uid==0 && stat.permissions.mode&0o022==0}
/// A whole firmware file. No symbolic links and no other name for it.
#[cfg_attr(not(feature="lxdde"),allow(dead_code))]
pub(super) fn read_service_firmware(path:&str)->Result<Vec<u8>,i64>{
    const MAX:u64=64*1024*1024;
    let name=path.strip_prefix("/lib/firmware/").ok_or(-abi::EINVAL)?;
    if path.len()>4096 || name.split('/').any(|p|matches!(p,""|"."|"..")){return Err(-abi::EINVAL);}
    root(|r|{
        for (end,_) in path.match_indices('/').skip(1){
            let above=r.entry(KERNEL,&path[..end])?.stat;
            if above.file_type!=FT_DIR || !trusted(&above){return Err(ViewError::Denied);}
        }
        let Found{ino,stat,..}=r.entry(KERNEL,path)?;
        if stat.file_type!=FT_FILE || stat.nlink!=1 || !trusted(&stat) || stat.permissions.mode&0o004==0
            || stat.size>MAX{return Err(ViewError::Denied);}
        let mut bytes=Vec::new();
        bytes.try_reserve_exact(stat.size as usize).map_err(|_|ViewError::Limit)?;
        bytes.resize(stat.size as usize,0);
        let n=r.read(KERNEL,ino,0,&mut bytes)?;
        bytes.truncate(n);
        Ok(bytes)
    })
}
/// One of the logs of the kernel, as `append_private_log` keeps them in the
/// other v12 root. Returns its size, and whether it had to start a new one.
pub(super) fn append_service_log(name:&str,data:&[u8])->Result<(u64,bool),i64>{
    const MAX:u64=1024*1024;
    if data.len()>4096 || !matches!(name,"kernel.log"|"aplicaciones.log"|"actualizaciones.log"){
        return Err(-abi::EACCES);
    }
    let now=crate::time::wall_secs();
    crate::drivers::encrypted_root::try_with_log(|r|{
        for dir in ["/var","/var/log"]{
            match r.entry(KERNEL,dir){
                Ok(f) if f.stat.file_type==FT_DIR && trusted(&f.stat)=>{},
                Err(ViewError::NotFound)=>{r.create(KERNEL,dir,0o700,true,now)?;},
                Ok(_)=>return Err(ViewError::Denied),
                Err(e)=>return Err(e),
            }
        }
        let path=|n:usize|if n==0{alloc::format!("/var/log/{name}")}else{alloc::format!("/var/log/{name}.{n}")};
        // All of them before changing any.
        let mut found=[None;4];
        for (n,found) in found.iter_mut().enumerate(){
            match r.entry(KERNEL,&path(n)){
                Ok(f) if f.stat.file_type==FT_FILE && f.stat.nlink==1 && trusted(&f.stat)=>
                    *found=Some((f.ino,f.stat)),
                Err(ViewError::NotFound)=>{},
                Ok(_)=>return Err(ViewError::Denied),
                Err(e)=>return Err(e),
            }
        }
        for (n,found) in found.iter().enumerate(){
            if found.is_some_and(|(_,stat)|stat.permissions.mode!=0o600){r.chmod(KERNEL,&path(n),0o600)?;}
        }
        let old=found[0].map_or(0,|(_,stat)|stat.size);
        let rotate=!data.is_empty() && old.saturating_add(data.len() as u64)>MAX;
        if rotate{
            for n in (0..3).rev(){
                if found[n].is_some(){r.rename(KERNEL,&path(n),&path(n+1),now)?;}
            }
        }
        let ino=match found[0]{
            Some((ino,_)) if !rotate=>ino,
            _=>r.create(KERNEL,&path(0),0o600,false,now)?,
        };
        let size=if data.is_empty(){old}else{r.write(KERNEL,ino,None,data,now)?};
        Ok((size,rotate))
    }).ok_or(-abi::EAGAIN)?.map_err(errno)
}
/// The first bytes of a file, for the kernel itself before any task runs. Its
/// permissions count as for any other caller with this identity.
pub(super) fn boot_read_prefix(path:&str,max:usize)->Result<Vec<u8>,i64>{
    if max>16*1024{return Err(-abi::EINVAL);}
    root(|r|{
        let found=r.lookup(KERNEL,path)?;
        if found.stat.file_type!=FT_FILE{return Err(ViewError::Denied);}
        let mut bytes=alloc::vec![0;found.stat.size.min(max as u64) as usize];
        let n=r.read(KERNEL,found.ino,0,&mut bytes)?;
        bytes.truncate(n);
        Ok(bytes)
    })
}
pub(super) fn load(path:PathRequest<'_>,credentials:Credentials,scope:Scope)->Result<Vec<u8>,i64>{
    host_only(scope,0)?;
    turn(|r|{
        let path=absolute(r,&credentials,path)?;
        r.load(credentials.filesystem_identity(),&path,MAX_PROGRAM).map_err(errno)
    })
}
pub(super) fn load_on_path(name:&str,search:&str,credentials:Credentials,scope:Scope,
    cwd:Option<(u64,&str)>)->Result<Vec<u8>,i64>{
    host_only(scope,0)?;
    let base=match cwd{
        Some((ino,hint))=>root(|r|r.locate(credentials.filesystem_identity(),ino,hint))?,
        None=>String::from("/"),
    };
    let mut denied=false;
    for (index,dir) in search.split(':').enumerate(){
        if index>=64{return Err(-abi::EINVAL);}
        let dir=if dir.starts_with('/'){String::from(dir)}
            else if dir.is_empty(){base.clone()}else{join(&base,dir)?};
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
    let found=directory(&credentials,path)?;
    Ok((found.ino,external_path(found.path)))
}
pub(super) fn cwd_path(ino:u64,hint:&str,credentials:Credentials,scope:Scope)->Result<String,i64>{
    host_only(scope,0)?;
    let found=directory(&credentials,PathRequest::Relative{ino,hint,tail:"."})?;
    Ok(external_path(found.path))
}
pub(super) fn access(path:AtPath<'_>,mode:u64,owner:DescriptorOwner,credentials:Credentials,scope:Scope)
    ->Result<u64,i64>{
    host_only(scope,owner.namespace)?;
    let found=find(owner,&credentials,path,true)?;
    if mode&2!=0{require(&credentials,found.stat,Access::WRITE)?;}
    if mode&4!=0{require(&credentials,found.stat,Access::READ)?;}
    if mode&1!=0{require(&credentials,found.stat,Access::EXECUTE)?;}
    Ok(0)
}
pub(super) fn path_metadata(path:AtPath<'_>,follow:bool,owner:DescriptorOwner,credentials:Credentials,scope:Scope)
    ->Result<Metadata,i64>{
    host_only(scope,owner.namespace)?;
    let found=find(owner,&credentials,path,follow)?;
    require(&credentials,found.stat,Access::READ)?;
    Ok(metadata(found.ino,found.stat))
}
pub(super) fn readlink(path:AtPath<'_>,owner:DescriptorOwner,credentials:Credentials,scope:Scope)
    ->Result<String,i64>{
    host_only(scope,owner.namespace)?;
    turn(|r|{
        let path=at(r,owner,&credentials,path)?;
        r.read_link(credentials.filesystem_identity(),&path).map_err(errno)
    })
}

impl ReadLease{
    pub(super) fn check_encrypted(&self,owner:DescriptorOwner,credentials:Credentials)->Result<(),i64>{
        if !self.encrypted || owner!=self.owner || owner.namespace!=0 || credentials!=self.credentials{
            return Err(-abi::EACCES);
        }
        Ok(())
    }
    /// Publishes the changes of everybody, not only those of this file.
    pub(super) fn encrypted_sync(&self,owner:DescriptorOwner,credentials:Credentials)->Result<(),i64>{
        self.check_encrypted(owner,credentials)?;
        change(|r|r.sync().map_err(errno))
    }
    fn encrypted_base(&self,owner:DescriptorOwner,credentials:Credentials)->Result<&str,i64>{
        self.check_encrypted(owner,credentials)?;
        self.directory_path.as_deref().ok_or(-abi::ENOTDIR)
    }
    pub(super) fn encrypted_read(&self,owner:DescriptorOwner,credentials:Credentials,offset:usize,
        out:&mut [u8])->Result<usize,i64>{
        self.check_encrypted(owner,credentials)?;
        if !self.readable() && !self.directory(){return Err(-abi::EACCES);}
        root(|r|r.read(credentials.filesystem_identity(),self.id,offset as u64,out))
    }
    /// At `offset`, or at the end. Returns where the written range ends.
    pub(super) fn encrypted_write(&self,owner:DescriptorOwner,credentials:Credentials,
        offset:Option<usize>,data:&[u8],mtime:u64)->Result<usize,i64>{
        self.check_encrypted(owner,credentials)?;
        let id=credentials.filesystem_identity();
        let end=change(|r|r.write(id,self.id,offset.map(|n|n as u64),data,mtime).map_err(errno))?;
        usize::try_from(end).map_err(|_|-abi::EINVAL)
    }
    pub(super) fn encrypted_truncate(&self,owner:DescriptorOwner,credentials:Credentials,len:u64,
        mtime:u64)->Result<(),i64>{
        self.check_encrypted(owner,credentials)?;
        change(|r|r.resize(credentials.filesystem_identity(),self.id,len,mtime).map_err(errno))
    }
    pub(super) fn encrypted_metadata(&self,owner:DescriptorOwner,credentials:Credentials)
        ->Result<Metadata,i64>{
        self.check_encrypted(owner,credentials)?;
        Ok(metadata(self.id,root(|r|r.stat(self.id))?))
    }
    pub(super) fn encrypted_page(&self,owner:DescriptorOwner,credentials:Credentials,skip:usize,
        max:usize,posix:bool)->Result<Vec<(String,u64,u8)>,i64>{
        let hint=self.encrypted_base(owner,credentials)?;
        if max==0 || max>64{return Err(-abi::EINVAL);}
        let id:Identity<'_>=credentials.filesystem_identity();
        root(|r|{
            let mut page=Vec::new();
            page.try_reserve_exact(max).map_err(|_|ViewError::Limit)?;
            let dots=if posix{2}else{0};
            if posix && skip==0{page.push((String::from("."),self.id,FT_DIR));}
            if posix && skip<2 && page.len()<max{
                let path=r.locate(id,self.id,hint)?;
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
        require(&target_credentials,root(|r|r.stat(self.id))?,rights(self.mode))?;
        Ok(Arc::new(Self{owner:target,credentials:target_credentials,id:self.id,mode:self.mode,
            directory_path:self.directory_path.clone(),scope:None,overlay_directory:false,model:false,
            encrypted:true,flock_ino:NO_FLOCK}))
    }
    pub(super) fn encrypted_chdir(&self,owner:DescriptorOwner,credentials:Credentials)
        ->Result<(u64,String),i64>{
        let hint=self.encrypted_base(owner,credentials)?;
        let found=directory(&credentials,PathRequest::Relative{ino:self.id,hint,tail:"."})?;
        Ok((found.ino,external_path(found.path)))
    }
}
