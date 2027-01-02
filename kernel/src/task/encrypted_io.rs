//! Experimental kernel-side dispatch contract for encrypted read-only
//! descriptors. Built only by the disposable encrypted RAM test feature.
//! Not installed in the native/Linux syscall tables, nor Fd/PROCS.
//! Future VFS admission must provide a sealed namespace and exclusive
//! volume leases, and drop this session on task exit or exec.
use alloc::string::String;
use soso_abi as abi;
use sosofs::permissions::DescriptorOwner;
use soso_secrets::encrypted_storage::read_view::{Stat,ViewError,
    namespace::{Namespace,handles::{Table,TaskOwner,Handle,Kind,HandleError}}};
use super::Credentials;

fn errno(e:HandleError)->i64{
    -match e{
        HandleError::Owner=>abi::EACCES,
        HandleError::InvalidHandle|HandleError::WrongKind=>abi::EBADF,
        HandleError::Revoked=>abi::EIO,
        HandleError::Limit=>abi::EMFILE,
        HandleError::View(e)=>match e{
            ViewError::Denied=>abi::EACCES,
            ViewError::InvalidPath|ViewError::Symlink=>abi::EINVAL,
            ViewError::NotFound|ViewError::Whiteout=>abi::ENOENT,
            ViewError::NotDirectory=>abi::ENOTDIR,
            ViewError::NotFile=>abi::EISDIR,
            ViewError::Limit=>abi::ENOSPC,
            ViewError::Exists=>abi::EEXIST,
            ViewError::NotEmpty=>abi::ENOTEMPTY,
            ViewError::NoSpace=>abi::ENOSPC,
            ViewError::Storage(_)=>abi::EIO,
        },
    }
}

// Snapshot from the existing scheduler API; no user-supplied PID, UID,
// FD table ID or namespace. PROCS is released before any volume I/O.
fn current()->Result<(TaskOwner,DescriptorOwner,Credentials),i64>{
    let pid=super::current_pid();
    let (owner,credentials)=super::current_file_authority()?;
    if pid==0 || super::current_pid()!=pid || owner.epoch==0{
        return Err(-abi::ESRCH);
    }
    Ok((TaskOwner{pid,space:owner.epoch},owner,credentials))
}

pub(crate) struct Session<'a>{
    table:Table<'a>,
    task:TaskOwner,
    owner:DescriptorOwner,
    credentials:Credentials,
}
impl<'a> Session<'a>{
    pub(crate) fn attach_current(namespace:Namespace<'a>,limit:usize)->Result<Self,i64>{
        let (task,owner,credentials)=current()?;
        let mut table=Table::new(namespace,task,limit).map_err(errno)?;
        table.validate_identity(task,credentials.filesystem_identity()).map_err(errno)?;
        let mut session=Self{table,task,owner,credentials};
        session.check()?;
        Ok(session)
    }
    fn check(&mut self)->Result<(),i64>{
        let (task,owner,credentials)=current()?;
        if task!=self.task{return Err(-abi::EACCES);}
        if owner!=self.owner || credentials!=self.credentials{
            self.table.revoke();
            return Err(-abi::EACCES);
        }
        self.table.validate_identity(task,credentials.filesystem_identity()).map_err(errno)
    }

    fn dispatch<T>(&mut self,f:impl FnOnce(&mut Table<'a>,TaskOwner)->Result<T,HandleError>)
        ->Result<T,i64>
    {
        self.check()?;
        let result=f(&mut self.table,self.task);
        // Never expose a result if credentials/owner changed during I/O.
        if let Err(e)=self.check(){
            self.table.revoke();
            return Err(e);
        }
        result.map_err(errno)
    }

    pub(crate) fn open(&mut self,path:&str,kind:Kind)->Result<Handle,i64>{
        self.dispatch(|table,owner|table.open(owner,path,kind))
    }
    pub(crate) fn open_at(&mut self,dir:Handle,path:&str,kind:Kind)->Result<Handle,i64>{
        self.dispatch(|table,owner|table.open_at(owner,dir,path,kind))
    }
    pub(crate) fn stat(&mut self,handle:Handle)->Result<Stat,i64>{
        self.dispatch(|table,owner|table.stat(owner,handle))
    }
    // Output must be a kernel-owned bounded buffer. User copying and
    // syscall pointer validation belong to the eventual VFS entrypoint.
    pub(crate) fn read(&mut self,handle:Handle,out:&mut [u8])->Result<usize,i64>{
        out.fill(0);
        let result=self.dispatch(|table,owner|table.read(owner,handle,out));
        if result.is_err(){out.fill(0);}
        result
    }
    pub(crate) fn pread(&mut self,handle:Handle,offset:u64,out:&mut [u8])->Result<usize,i64>{
        out.fill(0);
        let result=self.dispatch(|table,owner|table.pread(owner,handle,offset,out));
        if result.is_err(){out.fill(0);}
        result
    }
    pub(crate) fn seek(&mut self,handle:Handle,offset:u64)->Result<u64,i64>{
        self.dispatch(|table,owner|table.seek(owner,handle,offset))
    }
    pub(crate) fn read_dir(&mut self,handle:Handle)->Result<Option<String>,i64>{
        self.dispatch(|table,owner|table.read_dir(owner,handle))
    }
    pub(crate) fn rewind_dir(&mut self,handle:Handle)->Result<(),i64>{
        self.dispatch(|table,owner|table.rewind_dir(owner,handle))
    }
    pub(crate) fn close(&mut self,handle:Handle)->Result<(),i64>{
        let (task,owner,_)=current()?;
        if task!=self.task || owner!=self.owner{return Err(-abi::EACCES);}
        self.table.close(task,handle).map_err(errno)
    }
}
