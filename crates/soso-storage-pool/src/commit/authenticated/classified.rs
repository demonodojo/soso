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
