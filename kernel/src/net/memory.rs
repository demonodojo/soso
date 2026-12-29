//! Leaf-lock accounting of network buffer ownership. Drop never enters
//! NET or PROCS; admission uses PROCS.try_lock. Scheduler queries need
//! not take NET (which may be held by the caller).
//! For container owners, acquire PROCS only with try_lock and charge
//! while it remains held. Contention is separate from exhausted memory.
//! Never wait on PROCS while holding NET. Retain pre-allocation charges
//! and capacity reconciliation from the phase B accounting work.
use alloc::vec::Vec;
use spin::Mutex;
static CHARGES:Mutex<Vec<(u64,u64)>>=Mutex::new(Vec::new());

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub(crate) enum Refusal{Busy,NoMemory}
pub(super) const BUSY:i64=i64::MIN;
impl Refusal{
    pub(super) fn code(self)->i64{
        match self{Self::Busy=>BUSY,Self::NoMemory=>-soso_abi::ENOMEM}
    }
}
/// Retry only from syscall entrypoints that have released NET and PROCS
/// and rolled back any partial socket publication. Bound syscall
/// latency, not socket count or the admitted memory budget.
pub(super) fn retry_busy<T>(mut operation:impl FnMut()->Result<T,i64>)->Result<T,i64>{
    let mut deadline=None;
    loop{
        match operation(){Err(BUSY)=>{},result=>return result}
        let now=crate::arch::tsc::uptime_ms();
        if now>=*deadline.get_or_insert(now.saturating_add(1000)){return Err(-soso_abi::EAGAIN);}
        // Never block on PROCS from the NET lock, or indefinitely exceed
        // the retry deadline waiting for another accounting lock.
        drop(crate::task::PROCS.try_lock());
        core::hint::spin_loop();
    }
}

pub(super) struct Charge{owner:u64,pages:u64}
impl Charge{
    pub(super) fn new(owner:u64,bytes:usize)->Result<Self,Refusal>{
        let pages=u64::try_from(bytes.div_ceil(4096)).map_err(|_|Refusal::NoMemory)?;
        Self::new_pages(owner,pages)
    }
    fn new_pages(owner:u64,pages:u64)->Result<Self,Refusal>{
        if pages==0{return Ok(Self{owner,pages});}
        if owner==0{return Self::record(owner,pages);}
        crate::task::try_network_memory_admission(owner,pages,||Self::record(owner,pages))
    }
    /// Reserve the requested bytes before allocating the backing buffer.
    /// If the allocator returned a larger capacity, admit the difference
    /// before the buffer is published. A failure leaves the original
    /// reservation live until the caller drops the unpublished buffer.
    pub(super) fn cover(&mut self,bytes:usize)->Result<(),Refusal>{
        let needed=u64::try_from(bytes.div_ceil(4096)).map_err(|_|Refusal::NoMemory)?;
        if needed<=self.pages{return Ok(());}
        let mut extra=Self::new_pages(self.owner,needed-self.pages)?;
        self.pages=needed;
        extra.pages=0; // transfer responsibility for the admitted pages
        Ok(())
    }
    // Private ledger mutation. Non-kernel callers enter only through
    // the PROCS-locked admission above, never while CHARGES is held.
    fn record(owner:u64,pages:u64)->Result<Self,Refusal>{
        let mut charges=CHARGES.lock();
        if let Some((_,used))=charges.iter_mut().find(|(id,_)|*id==owner){
            *used=used.checked_add(pages).ok_or(Refusal::NoMemory)?;
        }else{
            charges.try_reserve(1).map_err(|_|Refusal::NoMemory)?;
            charges.push((owner,pages));
        }
        Ok(Self{owner,pages})
    }
}
impl Drop for Charge{
    fn drop(&mut self){
        if self.pages==0{return;}
        let mut charges=CHARGES.lock();
        let index=charges.iter().position(|(id,_)|*id==self.owner)
            .expect("network charge owner");
        let used=&mut charges[index].1;
        *used=used.checked_sub(self.pages).expect("network charge underflow");
        if *used==0{charges.swap_remove(index);}
    }
}
pub(crate) fn reserved_pages(owner:u64)->u64{
    CHARGES.lock().iter().find(|(id,_)|*id==owner).map_or(0,|(_,n)|*n)
}
#[cfg(feature="v12-test-root")]
pub(crate) fn diagnostic()->Result<(),&'static str>{
    let owner=u64::MAX;
    let before=reserved_pages(owner);
    // A nonexistent owner cannot receive a live charge. Exercise the
    // leaf ledger with synthetic tokens separately from admission.
    if !matches!(Charge::new(owner,4096),Err(Refusal::NoMemory)){return Err("unknown network owner");}
    {
        let _held=crate::task::PROCS.lock();
        if !matches!(Charge::new(owner,4096),Err(Refusal::Busy)){return Err("network admission under PROCS");}
    }
    let mut a=Charge::record(owner,2).map_err(|_|"network charge")?;
    a.cover(8192).map_err(|_|"network capacity reconciliation")?;
    if a.cover(8193).is_ok() || a.pages!=2{return Err("unadmitted network capacity");}
    let b=Charge::record(owner,1).map_err(|_|"network charge")?;
    if reserved_pages(owner)!=before+3{return Err("network memory aggregate");}
    drop(a);
    if reserved_pages(owner)!=before+1{return Err("network memory release");}
    drop(b);
    if reserved_pages(owner)!=before{return Err("network memory final release");}
    Ok(())
}
