//! Closed typed interface for the two authenticated pool backends.
//! No caller-supplied implementation can masquerade as an authenticated
//! allocator. Reclamation still requires the separate registry authority.
use super::*;
use block_dev::BlockDevice;
use delta::log::data::rotation::{BankAuthority,Rotating};
use dynamic::{Dynamic,LocationAuthority,DynamicEncryptedDevice,EncryptedSequence};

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

impl<D:BlockDevice,A:LocationAuthority> sealed::Sealed for Dynamic<D,A>{}
impl<D:BlockDevice,A:LocationAuthority> RegistryPool for Dynamic<D,A>{
    fn pin(&self)->Result<MapPin,CommitError>{Ok(Dynamic::pin(self)?.map)}
    fn snapshot(&self)->Result<crate::Snapshot,CommitError>{Dynamic::snapshot(self)}
    fn stage_registry(&mut self,owner:[u8;32],bytes:&[u8])->Result<RegistryAllocation,CommitError>{
        Dynamic::stage_registry(self,owner,bytes)
    }
    fn read_registry(&mut self,loc:RegistryAllocation,len:usize)->Result<Vec<u8>,CommitError>{
        Dynamic::read_registry(self,loc,len)
    }
    fn reclaim_registries(&mut self,owner:[u8;32],keep:Option<RegistryAllocation>)->Result<u64,CommitError>{
        Dynamic::reclaim_registries(self,owner,keep)
    }
}

use super::encrypted::{EncryptedAllocation,EncryptedDevice};
use delta::log::data::rotation::RotatingEncryptedDevice;
pub trait EncryptedPool:RegistryPool{
    type Device<'a>:BlockDevice where Self:'a;
    fn create_encrypted(&mut self,owner:[u8;32],blocks:u64,guarantee:u64,floor:u64)
        ->Result<EncryptedAllocation,CommitError>;
    fn encrypted_allocation(&self,owner:[u8;32])->Result<EncryptedAllocation,CommitError>;
    fn borrow_encrypted(&mut self,loc:EncryptedAllocation)->Result<Self::Device<'_>,CommitError>;

    /// Optional admission across short classified device loans. Caller
    /// holds the entire pool exclusively for the whole sequence and may
    /// interleave authenticated reads of a distinct historical volume.
    /// None means unsupported, not successful admission.
    fn plan_encrypted_sequence(&mut self,_:EncryptedAllocation,_:&[&[u64]])
        ->Result<Option<EncryptedSequence>,CommitError>{Ok(None)}
    fn write_encrypted_sequence(&mut self,_:EncryptedAllocation,_:&mut EncryptedSequence,
        _:&[(u64,&block_dev::Block)])->Result<(),CommitError>{Err(CommitError::Conflict)}
    fn finish_encrypted_sequence(&mut self,_:EncryptedAllocation,_:EncryptedSequence)
        ->Result<(),CommitError>{Err(CommitError::Conflict)}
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

impl<D:BlockDevice,A:LocationAuthority> EncryptedPool for Dynamic<D,A>{
    type Device<'a>=DynamicEncryptedDevice<'a,D,A> where Self:'a;
    fn create_encrypted(&mut self,owner:[u8;32],blocks:u64,guarantee:u64,floor:u64)->Result<EncryptedAllocation,CommitError>{
        Dynamic::create_encrypted(self,owner,blocks,guarantee,floor)
    }
    fn encrypted_allocation(&self,owner:[u8;32])->Result<EncryptedAllocation,CommitError>{
        Dynamic::encrypted_allocation(self,owner)
    }
    fn borrow_encrypted(&mut self,loc:EncryptedAllocation)->Result<Self::Device<'_>,CommitError>{
        Dynamic::borrow_encrypted(self,loc)
    }
    fn plan_encrypted_sequence(&mut self,loc:EncryptedAllocation,batches:&[&[u64]])
        ->Result<Option<EncryptedSequence>,CommitError>{
        Dynamic::plan_encrypted_sequence(self,loc,batches).map(Some)
    }
    fn write_encrypted_sequence(&mut self,loc:EncryptedAllocation,sequence:&mut EncryptedSequence,
        writes:&[(u64,&block_dev::Block)])->Result<(),CommitError>{
        Dynamic::write_encrypted_sequence(self,loc,sequence,writes)
    }
    fn finish_encrypted_sequence(&mut self,loc:EncryptedAllocation,sequence:EncryptedSequence)
        ->Result<(),CommitError>{
        Dynamic::finish_encrypted_sequence(self,loc,sequence)
    }
}
