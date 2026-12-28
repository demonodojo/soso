//! Leaf-lock accounting of network buffer ownership. Neither charge
//! nor Drop enters NET or PROCS; scheduler memory queries need not take
//! NET (which may be held by the thread asking for task information).
//! For container owners, acquire PROCS only with try_lock and charge
//! while it remains held, never through a blocking NET -> PROCS edge.
//! A busy lock says nothing about memory, so it is told apart from a full
//! budget: system calls release NET and try again (`retry_busy`), and the
//! poll keeps what it has for its next round.
//! Keep existing caps until all growth paths audited.
use alloc::vec::Vec;
use spin::Mutex;
static CHARGES:Mutex<Vec<(u64,u64)>>=Mutex::new(Vec::new());

/// Why a charge was not admitted.
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub(crate) enum Refusal{
    /// Another CPU, or this caller, holds a lock the accounting needs.
    Busy,
    NoMemory,
}
/// `Refusal::Busy` among errno values. It never reaches user space:
/// `retry_busy` is the only way out for the operations that can return it.
pub(super) const BUSY:i64=i64::MIN;
impl Refusal{
    pub(super) fn code(self)->i64{
        match self{Self::Busy=>BUSY,Self::NoMemory=>-soso_abi::ENOMEM}
    }
}

/// Upper bound for a system call that keeps finding the locks taken.
const BUSY_LIMIT_MS:u64=1000;

/// Run a network operation again while accounting is busy. For system calls
/// holding neither NET nor PROCS; `operation` must release NET and undo its
/// partial work before returning `BUSY`.
pub(super) fn retry_busy<T>(mut operation:impl FnMut()->Result<T,i64>)->Result<T,i64>{
    let mut limit=None;
    loop{
        match operation(){
            Err(BUSY)=>{}
            result=>return result,
        }
        let now=crate::arch::tsc::uptime_ms();
        if now>=*limit.get_or_insert(now+BUSY_LIMIT_MS){return Err(-soso_abi::EAGAIN);}
        // Wait for the current holder here, where NET is free.
        drop(crate::task::PROCS.lock());
        core::hint::spin_loop();
    }
}

pub(super) struct Charge{owner:u64,pages:u64}
impl Charge{
    pub(super) fn new(owner:u64,bytes:usize)->Result<Self,Refusal>{
        let pages=u64::try_from(bytes.div_ceil(4096)).map_err(|_|Refusal::NoMemory)?;
        if pages==0{return Ok(Self{owner,pages});}
        if owner==0{return Self::record(owner,pages);}
        crate::task::try_network_memory_admission(owner,pages,||Self::record(owner,pages))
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
    if Charge::new(owner,4096).is_ok(){return Err("unknown network owner");}
    {
        let _held=crate::task::PROCS.lock();
        // Not "no memory": that would drop datagrams and refuse sockets.
        if !matches!(Charge::new(owner,4096),Err(Refusal::Busy)){
            return Err("network admission under PROCS");
        }
    }
    let a=Charge::record(owner,2).map_err(|_|"network charge")?;
    let b=Charge::record(owner,1).map_err(|_|"network charge")?;
    if reserved_pages(owner)!=before+3{return Err("network memory aggregate");}
    drop(a);
    if reserved_pages(owner)!=before+1{return Err("network memory release");}
    drop(b);
    if reserved_pages(owner)!=before{return Err("network memory final release");}
    Ok(())
}
