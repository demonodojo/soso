//! Sparse descriptor storage. Occupied slots only; the
//! numeric value of an FD never determines the amount of storage.
//! All operations require the caller's existing process-table lock.
//! The process adapter reserves storage before acquiring resources.
use alloc::vec::Vec;
use soso_abi as abi;

struct Slot<T>{fd:usize,value:T,cloexec:bool}
pub(super) struct SparseSlots<T>{slots:Vec<Slot<T>>}
impl<T> SparseSlots<T>{
    pub(super) fn new()->Self{Self{slots:Vec::new()}}
    fn index(&self,fd:usize)->Result<usize,usize>{self.slots.binary_search_by_key(&fd,|s|s.fd)}
    pub(super) fn len(&self)->usize{self.slots.len()}
    pub(super) fn capacity(&self)->usize{self.slots.capacity()}
    pub(super) fn allocated_bytes(&self)->usize{
        self.slots.capacity().saturating_mul(Self::slot_size())
    }
    /// Geometric growth bounded by the actual remaining page budget.
    /// No fixed descriptor count and no quadratic one-slot reallocations.
    /// Policy exhaustion is EMFILE; allocator failure remains ENOMEM.
    pub(super) fn reserve_bounded(&mut self,count:usize,maximum:usize)->Result<(),i64>{
        let required=self.slots.len().checked_add(count).ok_or(-abi::ENOMEM)?;
        if required<=self.slots.capacity(){return Ok(());}
        if required>maximum{return Err(-abi::EMFILE);}
        if maximum==usize::MAX{return self.reserve(count);}
        let target=required.max(self.slots.capacity().saturating_mul(2)).min(maximum);
        self.slots.try_reserve_exact(target-self.slots.len()).map_err(|_|-abi::ENOMEM)
    }
    pub(super) fn count_below(&self,limit:usize)->usize{self.slots.partition_point(|s|s.fd<limit)}
    pub(super) const fn slot_size()->usize{core::mem::size_of::<Slot<T>>()}
    pub(super) fn get_mut(&mut self,fd:usize)->Option<&mut T>{
        let i=self.index(fd).ok()?;Some(&mut self.slots[i].value)
    }
    pub(super) fn values(&self)->impl Iterator<Item=&T>{self.slots.iter().map(|s|&s.value)}
    pub(super) fn values_mut(&mut self)->impl Iterator<Item=&mut T>{self.slots.iter_mut().map(|s|&mut s.value)}
    pub(super) fn retain(&mut self,mut keep:impl FnMut(&T)->bool){
        self.slots.retain(|s|keep(&s.value));
    }
    pub(super) fn get(&self,fd:usize)->Option<&T>{self.index(fd).ok().map(|i|&self.slots[i].value)}
    pub(super) fn flags(&self,fd:usize)->Option<bool>{self.index(fd).ok().map(|i|self.slots[i].cloexec)}
    pub(super) fn set_cloexec(&mut self,fd:usize,value:bool)->Result<(),i64>{
        let i=self.index(fd).map_err(|_|-abi::EBADF)?;
        self.slots[i].cloexec=value;Ok(())
    }
    /// Find a free number without scanning the numeric holes.
    pub(super) fn first_free(&self,min:usize,limit:usize)->Result<usize,i64>{
        if min>=limit{return Err(-abi::EMFILE);}
        let start=self.slots.partition_point(|s|s.fd<min);
        // For sorted unique FDs, fd[i] - (i - start) is monotonic.
        // Binary-search the end of the contiguous occupied prefix.
        let (mut lo,mut hi)=(start,self.slots.len());
        while lo<hi{
            let mid=lo+(hi-lo)/2;
            let expected=min.checked_add(mid-start).ok_or(-abi::EMFILE)?;
            if self.slots[mid].fd==expected{lo=mid+1;}else{hi=mid;}
        }
        let next=min.checked_add(lo-start).ok_or(-abi::EMFILE)?;
        if next>=limit{return Err(-abi::EMFILE);}
        Ok(next)
    }
    /// Reserve before acquiring an external resource. Reservations
    /// are capacity only and require the lock to remain held until
    /// installation; not a token surviving lock release.
    pub(super) fn reserve(&mut self,count:usize)->Result<(),i64>{
        self.slots.try_reserve(count).map_err(|_|-abi::ENOMEM)
    }
    pub(super) fn install_reserved(&mut self,fd:usize,limit:usize,value:T,cloexec:bool)
        ->Result<Option<T>,(i64,T)>{
        if fd>=limit{return Err((-abi::EBADF,value));}
        let slot=Slot{fd,value,cloexec};
        match self.index(fd){
            Ok(i)=>Ok(Some(core::mem::replace(&mut self.slots[i],slot).value)),
            Err(i)=>{
                if self.slots.len()==self.slots.capacity(){return Err((-abi::ENOMEM,slot.value));}
                self.slots.insert(i,slot);Ok(None)
            },
        }
    }
    pub(super) fn remove(&mut self,fd:usize)->Option<T>{
        self.index(fd).ok().map(|i|self.slots.remove(i).value)
    }
    pub(super) fn iter(&self)->impl Iterator<Item=(usize,&T,bool)>{
        self.slots.iter().map(|s|(s.fd,&s.value,s.cloexec))
    }
    /// Remove one CLOEXEC slot at a time; the caller owns the value
    /// and performs the established deferred close outside PROCS.
    pub(super) fn take_cloexec(&mut self)->Option<(usize,T)>{
        let i=self.slots.iter().position(|s|s.cloexec)?;
        let slot=self.slots.remove(i);Some((slot.fd,slot.value))
    }
}

#[cfg(feature="v12-test-root")]
pub(super) fn diagnostic()->Result<(),&'static str>{
    let mut slots=SparseSlots::new();
    let high=super::FD_NUMBER_BOUND.checked_sub(1).ok_or("fd range")?;
    if high<320{return Err("fd range too small");}
    slots.reserve(3).map_err(|_|"sparse reserve")?;
    slots.install_reserved(0,high+1,1u64,false).map_err(|_|"sparse install")?;
    slots.install_reserved(high,high+1,2,true).map_err(|_|"sparse high install")?;
    if slots.len()!=2 || slots.get(high)!=Some(&2) ||
        slots.first_free(0,high+1)!=Ok(1) ||
        slots.first_free(high,high+1)!=Err(-abi::EMFILE){
        return Err("sparse fd lookup");
    }
    slots.set_cloexec(0,true).map_err(|_|"sparse flags")?;
    if slots.flags(high)!=Some(true) || slots.take_cloexec()!=Some((0,1)) ||
        slots.first_free(0,high+1)!=Ok(0){return Err("sparse close");}
    if slots.install_reserved(high,high+1,3,false).map_err(|_|"sparse dup2")?!=Some(2){
        return Err("sparse replacement");
    }
    if slots.take_cloexec().is_some() || slots.remove(high)!=Some(3) || slots.len()!=0{
        return Err("sparse teardown");
    }
    // Exercise a contiguous prefix followed by multiple holes, including
    // starts in the middle and a quota lower than the next available FD.
    slots.reserve(5).map_err(|_|"sparse prefix reserve")?;
    for fd in [3usize,4,5,7,9]{
        slots.install_reserved(fd,high+1,fd as u64,false).map_err(|_|"sparse prefix install")?;
    }
    for (min,limit,expected) in [
        (0,high+1,Ok(0)),(3,high+1,Ok(6)),(4,6,Err(-abi::EMFILE)),
        (5,high+1,Ok(6)),(6,high+1,Ok(6)),(7,high+1,Ok(8)),
        (9,high+1,Ok(10)),(10,10,Err(-abi::EMFILE)),
    ]{
        if slots.first_free(min,limit)!=expected{return Err("sparse contiguous prefix");}
    }
    Ok(())
}
