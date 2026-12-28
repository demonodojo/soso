//! Closed typed interface for the two authenticated pool backends.
//! No caller-supplied implementation can masquerade as an authenticated
//! allocator. Reclamation still requires the separate registry authority.
use super::*;
use block_dev::BlockDevice;
use delta::log::data::rotation::{BankAuthority,Rotating};

mod sealed{
    pub trait Sealed{}
}
pub trait RegistryPool:sealed::Sealed{
    fn pin(&self)->Result<MapPin,CommitError>;
    fn snapshot(&self)->Result<crate::Snapshot,CommitError>;
    fn stage_registry(&mut self,owner:[u8;32],bytes:&[u8])->Result<RegistryAllocation,CommitError>;
    fn read_registry(&mut self,loc:RegistryAllocation,len:usize)->Result<Vec<u8>,CommitError>;
    fn reclaim_registries(&mut self,owner:[u8;32],keep:Option<RegistryAllocation>)->Result<u64,CommitError>;
}
macro_rules! registry_impl{
    ($ty:ident; $($generic:ident:$bound:ident),+) => {
        impl<$($generic:$bound),+> sealed::Sealed for $ty<$($generic),+>{}
        impl<$($generic:$bound),+> RegistryPool for $ty<$($generic),+>{
            fn pin(&self)->Result<MapPin,CommitError>{$ty::pin(self)}
            fn snapshot(&self)->Result<crate::Snapshot,CommitError>{$ty::snapshot(self)}
            fn stage_registry(&mut self,owner:[u8;32],bytes:&[u8])->Result<RegistryAllocation,CommitError>{
                $ty::stage_registry(self,owner,bytes)
            }
            fn read_registry(&mut self,loc:RegistryAllocation,len:usize)->Result<Vec<u8>,CommitError>{
                $ty::read_registry(self,loc,len)
            }
            fn reclaim_registries(&mut self,owner:[u8;32],keep:Option<RegistryAllocation>)->Result<u64,CommitError>{
                $ty::reclaim_registries(self,owner,keep)
            }
        }
    }
}
registry_impl!(AuthenticatedSession;D:DataIo,A:MapAuthority);
registry_impl!(Rotating;B:BlockDevice,D:BlockDevice,A:MapAuthority,S:BankAuthority);

use super::encrypted::{EncryptedAllocation,EncryptedDevice};
use delta::log::data::rotation::RotatingEncryptedDevice;
pub trait EncryptedPool:RegistryPool{
    type Device<'a>:BlockDevice where Self:'a;
    fn create_encrypted(&mut self,owner:[u8;32],blocks:u64,guarantee:u64,floor:u64)
        ->Result<EncryptedAllocation,CommitError>;
    fn encrypted_allocation(&self,owner:[u8;32])->Result<EncryptedAllocation,CommitError>;
    fn borrow_encrypted(&mut self,loc:EncryptedAllocation)->Result<Self::Device<'_>,CommitError>;
}
impl<D:DataIo,A:MapAuthority> EncryptedPool for AuthenticatedSession<D,A>{
    type Device<'a>=EncryptedDevice<'a,D,A> where Self:'a;
    fn create_encrypted(&mut self,owner:[u8;32],blocks:u64,guarantee:u64,floor:u64)->Result<EncryptedAllocation,CommitError>{
        AuthenticatedSession::create_encrypted(self,owner,blocks,guarantee,floor)
    }
    fn encrypted_allocation(&self,owner:[u8;32])->Result<EncryptedAllocation,CommitError>{
        AuthenticatedSession::encrypted_allocation(self,owner)
    }
    fn borrow_encrypted(&mut self,loc:EncryptedAllocation)->Result<Self::Device<'_>,CommitError>{
        AuthenticatedSession::borrow_encrypted(self,loc)
    }
}
impl<B:BlockDevice,D:BlockDevice,A:MapAuthority,S:BankAuthority> EncryptedPool for Rotating<B,D,A,S>{
    type Device<'a>=RotatingEncryptedDevice<'a,B,D,A,S> where Self:'a;
    fn create_encrypted(&mut self,owner:[u8;32],blocks:u64,guarantee:u64,floor:u64)->Result<EncryptedAllocation,CommitError>{
        Rotating::create_encrypted(self,owner,blocks,guarantee,floor)
    }
    fn encrypted_allocation(&self,owner:[u8;32])->Result<EncryptedAllocation,CommitError>{
        Rotating::encrypted_allocation(self,owner)
    }
    fn borrow_encrypted(&mut self,loc:EncryptedAllocation)->Result<Self::Device<'_>,CommitError>{
        Rotating::borrow_encrypted(self,loc)
    }
}
