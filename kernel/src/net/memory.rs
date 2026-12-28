//! Leaf-lock accounting of network buffer ownership. Neither charge
//! nor Drop enters NET or PROCS; scheduler memory queries need not take
//! NET (which may be held by the thread asking for task information).
//! For container owners, acquire PROCS only with try_lock and charge
//! while it remains held. Contention is backpressure, never a blocking
//! NET -> PROCS edge. Keep existing caps until all growth paths audited.
use alloc::vec::Vec;
use spin::Mutex;
static CHARGES:Mutex<Vec<(u64,u64)>>=Mutex::new(Vec::new());

pub(super) struct Charge{owner:u64,pages:u64}
impl Charge{
    pub(super) fn new(owner:u64,bytes:usize)->Result<Self,()>{
        let pages=u64::try_from(bytes.div_ceil(4096)).map_err(|_|())?;
        if pages==0{return Ok(Self{owner,pages});}
        if owner==0{return Self::record(owner,pages);}
        crate::task::try_network_memory_admission(owner,pages,||Self::record(owner,pages))
    }
    // Private ledger mutation. Non-kernel callers enter only through
    // the PROCS-locked admission above, never while CHARGES is held.
    fn record(owner:u64,pages:u64)->Result<Self,()>{
        let mut charges=CHARGES.lock();
        if let Some((_,used))=charges.iter_mut().find(|(id,_)|*id==owner){
            *used=used.checked_add(pages).ok_or(())?;
        }else{
            charges.try_reserve(1).map_err(|_|())?;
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
        if Charge::new(owner,4096).is_ok(){return Err("network admission under PROCS");}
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
