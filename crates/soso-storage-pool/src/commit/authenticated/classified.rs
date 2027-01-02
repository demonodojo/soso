//! Closed typed interface for authenticated pool backends.
//! No caller-supplied implementation can masquerade as an authenticated
//! allocator. Reclamation still requires the separate registry authority.
use super::*;
use block_dev::BlockDevice;
use delta::log::data::rotation::{BankAuthority,Rotating};
use dynamic::{Dynamic,LocationAuthority,DynamicEncryptedDevice,EncryptedSequence,
    primary::{Primary,PrimaryAuthority,PrimaryPin,PrimaryEncryptedDevice,PrimarySequence}};

/// Versioned selection, not a conversion between digest formats.
/// Canonical refers to the authenticated allocator image; Primary binds
/// the exact primary locator and roots. Consumers needing an exact map
/// pin must explicitly handle the profile rather than reinterpret it.
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum PoolSelector{Canonical(MapPin),Primary(PrimaryPin)}
impl PoolSelector{
    pub fn binding(self)->[u8;32]{match self{Self::Canonical(p)=>p.binding,Self::Primary(p)=>p.pool}}
    pub fn generation(self)->u64{match self{Self::Canonical(p)=>p.generation,Self::Primary(p)=>p.generation}}
    pub fn canonical(self)->Result<MapPin,CommitError>{
        match self{Self::Canonical(p)=>Ok(p),Self::Primary(_)=>Err(CommitError::Conflict)}
    }
}

/// Non-cloneable and backend-tagged admission. No caller can construct
/// a token or substitute a different pool format.
pub struct ClassifiedSequence(Option<SequenceKind>);
enum SequenceKind{Dynamic(EncryptedSequence),Primary(PrimarySequence)}

mod sealed{
    pub trait Sealed{}
}
pub trait RegistryPool:sealed::Sealed{
    /// Compatibility accessor for protocols whose persisted format
    /// explicitly contains a canonical MapPin. Primary fails closed.
    fn pin(&self)->Result<MapPin,CommitError>;
    fn selector(&self)->Result<PoolSelector,CommitError>{
        Ok(PoolSelector::Canonical(self.pin()?))
    }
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
    /// Legacy profiles retain historical copies but cannot authorize
    /// reclamation via a role. Primary persists the role at creation.
    fn create_retained(&mut self,owner:[u8;32],blocks:u64,guarantee:u64,floor:u64)
        ->Result<EncryptedAllocation,CommitError>{self.create_encrypted(owner,blocks,guarantee,floor)}
    fn encrypted_role(&self,loc:EncryptedAllocation)->Result<crate::EncryptedRole,CommitError>{
        if self.encrypted_allocation(loc.owner)?!=loc{return Err(CommitError::Conflict);}
        Ok(crate::EncryptedRole::Unclassified)
    }
    fn encrypted_allocation(&self,owner:[u8;32])->Result<EncryptedAllocation,CommitError>;
    fn borrow_encrypted(&mut self,loc:EncryptedAllocation)->Result<Self::Device<'_>,CommitError>;

    /// Only the primary format can physically reclaim typed retention.
    /// The caller authenticates independent OTA retirement and a durable
    /// exact publication intent; these methods are trusted offline APIs.
    fn verify_reclaim_context(&mut self,_:PrimaryPin,_:&[[u8;32]])->Result<(),CommitError>{
        Err(CommitError::Conflict)
    }
    /// Trusted offline migration of an authenticated legacy retained
    /// incarnation, never a generic role setter. Other formats reject.
    fn preview_legacy_retention_role(&mut self,_:PrimaryPin,_:EncryptedAllocation,_:EncryptedAllocation)
        ->Result<PrimaryPin,CommitError>{Err(CommitError::Conflict)}
    fn publish_legacy_retention_role(&mut self,_:PrimaryPin,_:EncryptedAllocation,_:EncryptedAllocation,
        _:PrimaryPin)->Result<(),CommitError>{Err(CommitError::Conflict)}
    fn preview_retention_reclaim(&mut self,_:PrimaryPin,_:EncryptedAllocation,_:EncryptedAllocation)
        ->Result<(PrimaryPin,u64),CommitError>{Err(CommitError::Conflict)}
    fn publish_retention_reclaim(&mut self,_:PrimaryPin,_:EncryptedAllocation,_:EncryptedAllocation,
        _:PrimaryPin,_:u64)->Result<(),CommitError>{Err(CommitError::Conflict)}

    /// Optional admission across short classified device loans. Caller
    /// holds the entire pool exclusively for the whole sequence and may
    /// interleave authenticated reads of a distinct historical volume.
    /// None means unsupported, not successful admission.
    fn plan_encrypted_sequence(&mut self,_:EncryptedAllocation,_:&[&[u64]])
        ->Result<Option<ClassifiedSequence>,CommitError>{Ok(None)}
    fn write_encrypted_sequence(&mut self,_:EncryptedAllocation,_:&mut ClassifiedSequence,
        _:&[(u64,&block_dev::Block)])->Result<(),CommitError>{Err(CommitError::Conflict)}
    /// Read through the sequence: its writes may not be selected, and
    /// therefore not visible to an ordinary loan, until it is finished.
    fn read_encrypted_sequence(&mut self,loc:EncryptedAllocation,_:&mut ClassifiedSequence,
        n:u64,out:&mut block_dev::Block)->Result<(),CommitError>{
        let mut dev=self.borrow_encrypted(loc)?;
        dev.invalidate_block(n);
        if dev.read_block(n,out).is_err() || dev.last_read_cached(){
            out.fill(0);return Err(CommitError::Io);
        }
        Ok(())
    }
    fn finish_encrypted_sequence(&mut self,_:EncryptedAllocation,_:ClassifiedSequence)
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
        ->Result<Option<ClassifiedSequence>,CommitError>{
        Dynamic::plan_encrypted_sequence(self,loc,batches).map(|t|Some(ClassifiedSequence(Some(SequenceKind::Dynamic(t)))))
    }
    fn write_encrypted_sequence(&mut self,loc:EncryptedAllocation,sequence:&mut ClassifiedSequence,
        writes:&[(u64,&block_dev::Block)])->Result<(),CommitError>{
        let Some(SequenceKind::Dynamic(mut token))=sequence.0.take() else{
            return Err(CommitError::Conflict);
        };
        Dynamic::write_encrypted_sequence(self,loc,&mut token,writes)?;
        sequence.0=Some(SequenceKind::Dynamic(token));Ok(())
    }
    fn finish_encrypted_sequence(&mut self,loc:EncryptedAllocation,sequence:ClassifiedSequence)
        ->Result<(),CommitError>{
        match sequence.0{
            Some(SequenceKind::Dynamic(t))=>Dynamic::finish_encrypted_sequence(self,loc,t),
            _=>Err(CommitError::Conflict),
        }
    }
}

impl<D:BlockDevice,A:PrimaryAuthority> sealed::Sealed for Primary<D,A>{}
impl<D:BlockDevice,A:PrimaryAuthority> RegistryPool for Primary<D,A>{
    fn pin(&self)->Result<MapPin,CommitError>{self.selector()?.canonical()}
    fn selector(&self)->Result<PoolSelector,CommitError>{Ok(PoolSelector::Primary(Primary::pin(self)?))}
    fn snapshot(&self)->Result<crate::Snapshot,CommitError>{Primary::snapshot(self)}
    fn stage_registry(&mut self,owner:[u8;32],bytes:&[u8])->Result<RegistryAllocation,CommitError>{
        Primary::stage_registry(self,owner,bytes)
    }
    fn read_registry(&mut self,loc:RegistryAllocation,len:usize)->Result<Vec<u8>,CommitError>{
        Primary::read_registry(self,loc,len)
    }
    fn reclaim_registries(&mut self,owner:[u8;32],keep:Option<RegistryAllocation>)->Result<u64,CommitError>{
        Primary::reclaim_registries(self,owner,keep)
    }
}
impl<D:BlockDevice,A:PrimaryAuthority> EncryptedPool for Primary<D,A>{
    type Device<'a>=PrimaryEncryptedDevice<'a,D,A> where Self:'a;
    fn create_encrypted(&mut self,owner:[u8;32],blocks:u64,guarantee:u64,floor:u64)->Result<EncryptedAllocation,CommitError>{
        Primary::create_encrypted(self,owner,blocks,guarantee,floor)
    }
    fn create_retained(&mut self,owner:[u8;32],blocks:u64,guarantee:u64,floor:u64)->Result<EncryptedAllocation,CommitError>{
        Primary::create_retained(self,owner,blocks,guarantee,floor)
    }
    fn encrypted_role(&self,loc:EncryptedAllocation)->Result<crate::EncryptedRole,CommitError>{
        Primary::encrypted_role(self,loc)
    }
    fn encrypted_allocation(&self,owner:[u8;32])->Result<EncryptedAllocation,CommitError>{
        Primary::encrypted_allocation(self,owner)
    }
    fn borrow_encrypted(&mut self,loc:EncryptedAllocation)->Result<Self::Device<'_>,CommitError>{
        Primary::borrow_encrypted(self,loc)
    }
    fn verify_reclaim_context(&mut self,expected:PrimaryPin,external:&[[u8;32]])->Result<(),CommitError>{
        Primary::verify_reclaim_context(self,expected,external)
    }
    fn preview_legacy_retention_role(&mut self,expected:PrimaryPin,active:EncryptedAllocation,
        retained:EncryptedAllocation)->Result<PrimaryPin,CommitError>{
        Primary::preview_legacy_retention_role(self,expected,active,retained)
    }
    fn publish_legacy_retention_role(&mut self,expected:PrimaryPin,active:EncryptedAllocation,
        retained:EncryptedAllocation,next:PrimaryPin)->Result<(),CommitError>{
        Primary::publish_legacy_retention_role(self,expected,active,retained,next)
    }
    fn preview_retention_reclaim(&mut self,expected:PrimaryPin,active:EncryptedAllocation,retained:EncryptedAllocation)
        ->Result<(PrimaryPin,u64),CommitError>{
        Primary::preview_retention_reclaim(self,expected,active,retained)
    }
    fn publish_retention_reclaim(&mut self,expected:PrimaryPin,active:EncryptedAllocation,retained:EncryptedAllocation,
        next:PrimaryPin,released:u64)->Result<(),CommitError>{
        Primary::publish_retention_reclaim(self,expected,active,retained,next,released)
    }
    fn plan_encrypted_sequence(&mut self,loc:EncryptedAllocation,batches:&[&[u64]])
        ->Result<Option<ClassifiedSequence>,CommitError>{
        Primary::plan_encrypted_sequence(self,loc,batches).map(|t|Some(ClassifiedSequence(Some(SequenceKind::Primary(t)))))
    }
    fn write_encrypted_sequence(&mut self,loc:EncryptedAllocation,sequence:&mut ClassifiedSequence,
        writes:&[(u64,&block_dev::Block)])->Result<(),CommitError>{
        let Some(SequenceKind::Primary(mut token))=sequence.0.take() else{
            return Err(CommitError::Conflict);
        };
        Primary::write_encrypted_sequence(self,loc,&mut token,writes)?;
        sequence.0=Some(SequenceKind::Primary(token));Ok(())
    }
    fn read_encrypted_sequence(&mut self,loc:EncryptedAllocation,sequence:&mut ClassifiedSequence,
        n:u64,out:&mut block_dev::Block)->Result<(),CommitError>{
        let Some(SequenceKind::Primary(mut token))=sequence.0.take() else{
            return Err(CommitError::Conflict);
        };
        Primary::read_encrypted_sequence(self,loc,&mut token,n,out)?;
        sequence.0=Some(SequenceKind::Primary(token));Ok(())
    }
    fn finish_encrypted_sequence(&mut self,loc:EncryptedAllocation,sequence:ClassifiedSequence)
        ->Result<(),CommitError>{
        match sequence.0{
            Some(SequenceKind::Primary(t))=>Primary::finish_encrypted_sequence(self,loc,t),
            _=>Err(CommitError::Conflict),
        }
    }
}
