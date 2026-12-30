//! Native initial-exec TLS for the startup ELF graph. Each thread receives
//! a fresh copy of the immutable templates and a variant-II thread pointer.
use super::*;
use alloc::vec::Vec;

const BASE: u64 = 0x6100_0000;
const END: u64 = 0x6800_0000;
const MAX_TLS: u64 = 1024 * 1024;
const TCB: u64 = 128;

pub struct Module {
    pub offset: i64,
    pub size: u64,
    pub image: Vec<u8>,
}

#[derive(Clone,Copy)]
enum SlotState{
    Live(u64),
    Dead,
    // None is a permanent quarantine (e.g. unavailable shootdown).
    Retiring(Option<crate::arch::apic::TlbTicket>),
}
#[derive(Clone,Copy)]
struct ThreadSlot{start:u64,state:SlotState}

pub struct Layout {
    pub modules: Vec<Option<Module>>,
    span: u64,
    next: u64,
    first: Option<u64>,
    slots:Vec<ThreadSlot>,
}

impl Layout {
    pub fn new() -> Self {
        Self { modules: Vec::new(), span: 0, next: BASE, first: None,slots:Vec::new() }
    }

    pub fn add(&mut self, data: &[u8]) -> Result<(), &'static str> {
        let elf = ElfFile::new(data)?;
        let mut module = None;
        for p in elf.program_iter() {
            if p.get_type()? != Type::Tls { continue; }
            if module.is_some() { return Err("duplicate PT_TLS"); }
            let align = p.align().max(1);
            let size = p.mem_size();
            if !align.is_power_of_two() || align > 4096 || size == 0 ||
                p.file_size()>size || p.virtual_addr()%align != 0 {
                return Err("invalid PT_TLS");
            }
            let bytes=file_slice(data,p.offset(),p.file_size())?;
            let mut image=Vec::new();
            image.try_reserve_exact(bytes.len()).map_err(|_|"TLS image allocation")?;
            image.extend_from_slice(bytes);
            let span = self.span.checked_add(size).and_then(|v|v.checked_next_multiple_of(align))
                .ok_or("TLS overflow")?;
            if span>MAX_TLS { return Err("TLS too large"); }
            self.span=span;
            module=Some(Module {offset: -(span as i64),size,image});
        }
        self.modules.try_reserve(1).map_err(|_|"TLS module index allocation")?;
        self.modules.push(module);
        Ok(())
    }

    pub fn present(&self) -> bool { self.modules.iter().any(Option::is_some) }

    pub fn allocate(&mut self, space: &AddrSpace) -> Option<u64> {
        self.allocate_budgeted(space,u64::MAX)
    }

    fn len(&self)->Option<u64>{
        self.span.checked_next_multiple_of(4096)?.checked_add(TCB)?.checked_next_multiple_of(4096)
    }
    fn slot_pages(capacity:usize)->u64{
        (capacity as u64).saturating_mul(core::mem::size_of::<ThreadSlot>() as u64).div_ceil(4096)
    }
    pub fn storage_pages(&self)->u64{
        let modules=(self.modules.capacity() as u64)
            .saturating_mul(core::mem::size_of::<Option<Module>>() as u64).div_ceil(4096);
        let images=self.modules.iter().flatten().fold(0u64,|sum,m|
            sum.saturating_add((m.image.capacity() as u64).div_ceil(4096)));
        let retired=self.slots.iter().filter(|s|matches!(s.state,SlotState::Retiring(_))).count() as u64;
        modules.saturating_add(images).saturating_add(Self::slot_pages(self.slots.capacity()))
            .saturating_add(retired.saturating_mul(self.len().unwrap_or(u64::MAX)/4096))
    }

    /// Retire only kernel-owned thread slots, identified by tid, not a
    /// user-adjustable FS base. No waiting under PROCS. Pinned slots stay
    /// charged and are retried at the next allocation. Detached physical
    /// frames follow the normal TLB retirement queue; the VA is also
    /// quarantined until a subsequent all-CPU ticket is complete.
    fn reap(&mut self,space:&AddrSpace){
        let Some(len)=self.len() else{return;};
        let mut i=0;
        while i<self.slots.len(){
            let slot=self.slots[i];
            match slot.state{
                SlotState::Live(_)=>{},
                SlotState::Dead=>{
                    if let Some(_guard)=crate::mm::reclaim::guard_unpinned_range(space,slot.start,len){
                        crate::mm::reclaim::forget_range(space,slot.start,len);
                        space.unmap_range(slot.start,len);
                        self.slots[i].state=SlotState::Retiring(crate::arch::apic::request_tlb_retirement());
                    }
                },
                SlotState::Retiring(Some(ticket)) if ticket.complete()=>{
                    self.slots.remove(i);continue;
                },
                SlotState::Retiring(_)=>{},
            }
            i+=1;
        }
    }

    pub fn release_thread(&mut self,space:&AddrSpace,tid:u64){
        if let Some(slot)=self.slots.iter_mut().find(|s|matches!(s.state,SlotState::Live(owner) if owner==tid)){
            slot.state=SlotState::Dead;
        }
        self.reap(space);
    }

    fn first_gap(&self)->Option<(u64,usize)>{
        let len=self.len()?;
        let mut start=self.next;let mut index=0;
        for slot in &self.slots{
            if start.checked_add(len)?<=slot.start{break;}
            start=slot.start.checked_add(len)?;index+=1;
        }
        if start.checked_add(len)? > END{return None;}
        Some((start,index))
    }

    pub fn allocate_thread(&mut self,space:&AddrSpace,tid:u64,available:u64)->Option<u64>{
        if tid==0 || self.first.is_none() ||
            self.slots.iter().any(|s|matches!(s.state,SlotState::Live(owner) if owner==tid)){return None;}
        self.reap(space);
        let len=self.len()?;
        let (start,index)=self.first_gap()?;
        let end=start.checked_add(len)?;
        if end>END{return None;}
        if (start..end).step_by(4096).any(|va|space.is_mapped(va)){return None;}
        let cost=(len/4096).checked_add(space.range_table_pages(start,len)?)?;
        let mut room=available;
        if self.slots.len()==self.slots.capacity(){
            // The old slot array remains live while admitting its replacement.
            let capacity=self.slots.len().checked_add(1)?;
            if room.checked_sub(Self::slot_pages(capacity))? < cost{return None;}
            let mut next=Vec::new();next.try_reserve_exact(capacity).ok()?;
            room=available.checked_sub(Self::slot_pages(next.capacity()))?;
            if room<cost{return None;}
            next.extend_from_slice(&self.slots);self.slots=next;
        }
        if room<cost{return None;}
        match self.allocate_at(space,start,room){
            Some(tp)=>{
                self.slots.insert(index,ThreadSlot{start,state:SlotState::Live(tid)});
                Some(tp)
            },
            None=>{
                // The range helper may have rolled back partially
                // installed leaves. Quarantine the VA even on error.
                self.slots.insert(index,ThreadSlot{start,
                    state:SlotState::Retiring(crate::arch::apic::request_tlb_retirement())});
                None
            }
        }
    }

    pub fn allocate_budgeted(&mut self,space:&AddrSpace,available:u64)->Option<u64>{
        if self.first.is_some(){return None;}
        let len=self.len()?;
        let start=super::aslr::choose(BASE,BASE+0x100_0000,len,4096).ok()?;
        let tp=self.allocate_at(space,start,available)?;
        self.first=Some(start);self.next=start.checked_add(len)?;
        Some(tp)
    }

    fn allocate_at(&self,space:&AddrSpace,start:u64,available:u64)->Option<u64>{
        let span=self.span.checked_next_multiple_of(4096)?;
        let len=self.len()?;
        let end=start.checked_add(len)?;
        if end>END{return None;}
        let tp=start+span;
        space.map_fresh_range_budgeted(start,len,super::super::addrspace::UserProt::Rw,available)?;
        let result=(|| {
            for m in self.modules.iter().flatten() {
                space.write(tp.checked_add_signed(m.offset)?,&m.image)?;
            }
            space.write(tp,&tp.to_le_bytes())?;
            // Native stack protector expects FS:0x28; inherit a process-local
            // canary from the initialized main block for subsequent threads.
            let canary = if self.first.is_none() { 0x00c0_ffee_5050_1234u64 } else {
                let mut bytes=[0u8;8];
                space.read(self.first?+span+0x28,&mut bytes)?;
                u64::from_le_bytes(bytes)
            };
            space.write(tp+0x28,&(canary & !0xff).to_le_bytes())?;
            Some(tp)
        })();
        if result.is_none() {space.unmap_range(start,len);return None}
        result
    }
}


#[cfg(feature="v12-test-root")]
pub(in crate::task) fn retirement_diagnostic()->Result<(),&'static str>{
    let space=AddrSpace::new().ok_or("TLS diagnostic address space")?;
    let mut layout=Layout::new();
    // Deterministic main TCB in a private, never activated test tree.
    layout.allocate_at(&space,BASE,4).ok_or("TLS main fixture")?;
    layout.first=Some(BASE);layout.next=BASE+4096;
    if layout.allocate_thread(&space,1,1).is_some() || !layout.slots.is_empty(){
        return Err("TLS budget must include slot index");
    }
    let a=layout.allocate_thread(&space,1,2).ok_or("TLS thread fixture")?;
    let b=layout.allocate_thread(&space,2,2).ok_or("TLS second thread fixture")?;
    if a==b || layout.allocate_thread(&space,2,8).is_some(){
        return Err("TLS duplicate owner");
    }
    layout.release_thread(&space,99);
    if !space.is_mapped(a) || !space.is_mapped(b){return Err("TLS foreign owner");}
    crate::mm::reclaim::pin_range(&space,a,4096).ok_or("TLS pin fixture")?;
    layout.release_thread(&space,1);
    let pinned=space.is_mapped(a) && layout.slots.iter().any(|s|
        s.start==a && matches!(s.state,SlotState::Dead));
    crate::mm::reclaim::unpin_range(&space,a,4096);
    if !pinned{return Err("TLS pinned retirement");}
    layout.reap(&space);
    if space.is_mapped(a) || !space.is_mapped(b) || !space.is_mapped(BASE){
        return Err("TLS detach only owned range");
    }
    // Never block on remote acknowledgements in the diagnostic either.
    let reusable=layout.slots.iter().find(|s|s.start==a).is_some_and(|s|
        matches!(s.state,SlotState::Retiring(Some(ticket)) if ticket.complete()));
    layout.reap(&space);
    if reusable && layout.slots.iter().any(|s|s.start==a){return Err("TLS acknowledged slot not released");}
    let quarantined=layout.slots.iter().any(|s|s.start==a);
    // Inspect the allocator before another reap can change the state.
    if layout.first_gap().map(|(start,_)|start==a)!=Some(!quarantined){
        return Err("TLS quarantined slot treated as free");
    }
    let permanent=layout.slots.iter().any(|s|s.start==a && matches!(s.state,SlotState::Retiring(None)));
    let c=layout.allocate_thread(&space,3,8).ok_or("TLS next thread fixture")?;
    if permanent && c==a{return Err("TLS quarantined VA reused");}
    let mut canary=[0;8];space.read(c+0x28,&mut canary).ok_or("TLS canary read")?;
    if u64::from_le_bytes(canary)!=0x00c0_ffee_5050_1200{return Err("TLS canary not initialized");}
    Ok(())
}
