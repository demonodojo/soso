//! Espacio de direcciones de un proceso: un PML4 propio que comparte las
//! entradas del kernel (mitades altas) y mapea el usuario en la mitad baja.
//!
//! El kernel puede ejecutar con cualquier CR3 de proceso porque las
//! entradas L4 del kernel apuntan a las MISMAS tablas L3: cualquier cambio
//! posterior en mapeos del kernel dentro de esas tablas se ve en todos.
//! (Los mapeos del kernel no crean entradas L4 nuevas tras el arranque.)
//!
//! El PML4 se comparte entre hilos del mismo proceso vía `Arc`: el árbol
//! solo se libera cuando cae la última referencia.

use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use crate::mm;
use spin::Mutex;

static NEXT_ADDR_SPACE_ID: AtomicU64 = AtomicU64::new(1);
use super::mmap::{self, MmapRegion};
use x86_64::registers::control::Cr3Flags;
use x86_64::structures::paging::{
    FrameAllocator, FrameDeallocator, Mapper, OffsetPageTable, Page, PageTable, PageTableFlags,
    PhysFrame, Size2MiB, Size4KiB, Translate,
};
use x86_64::VirtAddr;

/// Los binarios se enlazan a esta dirección (ET_EXEC, link.ld de user/).
pub const USER_BASE: u64 = 0x40_0000;
/// Tope del código+datos+brk de un proceso.
pub const BRK_MAX: u64 = 0x6000_0000;
/// La pila del usuario: [STACK_TOP - STACK_SIZE, STACK_TOP).
pub const STACK_TOP: u64 = 0x7000_0000;
pub const STACK_SIZE: u64 = 64 * 1024;
/// La pila crece por fallo hasta este tope (como los 8 MiB de Linux): los 64 KiB
/// de arriba se mapean al crear el proceso, el resto bajo demanda. cargo tiene
/// marcos de varias páginas (`commands::add::cli`) y moría en el primer fallo.
pub const STACK_MAX: u64 = 8 * 1024 * 1024;
/// Límite superior de cualquier dirección de usuario válida: toda la
/// entrada L4[0] (la ventana mmap de modelos llega hasta MMAP_LIMIT).
pub const USER_MAX: u64 = 0x80_0000_0000;

/// Permisos de una hoja de usuario (W^X: datos con NX, código sin WRITABLE).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UserProt {
    R,
    Rw,
    Rx,
    /// Transición: binarios antiguos con texto y datos en la misma página.
    Rwx,
}

impl UserProt {
    pub fn leaf_flags(self) -> PageTableFlags {
        match self {
            UserProt::R => PageTableFlags::PRESENT
                .union(PageTableFlags::USER_ACCESSIBLE)
                .union(PageTableFlags::NO_EXECUTE),
            UserProt::Rw => PageTableFlags::PRESENT
                .union(PageTableFlags::WRITABLE)
                .union(PageTableFlags::USER_ACCESSIBLE)
                .union(PageTableFlags::NO_EXECUTE),
            UserProt::Rx => PageTableFlags::PRESENT.union(PageTableFlags::USER_ACCESSIBLE),
            UserProt::Rwx => PageTableFlags::PRESENT
                .union(PageTableFlags::WRITABLE)
                .union(PageTableFlags::USER_ACCESSIBLE),
        }
    }

    pub fn writable(self) -> bool {
        matches!(self, UserProt::Rw | UserProt::Rwx)
    }

    pub fn exec(self) -> bool {
        matches!(self, UserProt::Rx | UserProt::Rwx)
    }

    pub fn merge(self, other: Self) -> Self {
        if self == other {
            return self;
        }
        let w = self.writable() || other.writable();
        let x = self.exec() || other.exec();
        match (w, x) {
            (false, false) => UserProt::R,
            (true, false) => UserProt::Rw,
            (false, true) => UserProt::Rx,
            (true, true) => UserProt::Rwx,
        }
    }
}

/// Tablas intermedias: sin NX (un NX en un nivel superior bloquearía todo el subárbol).
const PARENT_FLAGS: PageTableFlags = PageTableFlags::PRESENT
    .union(PageTableFlags::WRITABLE)
    .union(PageTableFlags::USER_ACCESSIBLE);

/// Tope del montón (`sbrk`). Es del espacio y no del hilo: con una copia por
/// hilo, quien crecía dejaba a los demás con un tope antiguo (issue #95).
#[derive(Clone, Copy, Default)]
struct Brk {
    actual: u64,
    minimo: u64,
}

/// Regiones mmap compartidas entre hilos del mismo AddrSpace.
pub struct MmapBook {
    pub regions: Vec<MmapRegion>,
    pub next: u64,
    revision: u64,
}

impl MmapBook{
    pub(super) fn storage_pages_for(capacity:usize)->u64{
        u64::try_from(capacity.saturating_mul(core::mem::size_of::<MmapRegion>()).div_ceil(4096))
            .unwrap_or(u64::MAX)
    }
    fn storage_pages(&self)->u64{Self::storage_pages_for(self.regions.capacity())}
    /// Called under the same PROCS admission as the new mapping. Charge
    /// the complete replacement allocation while the old list is live.
    pub(super) fn reserve_region(&mut self,available:u64)->Result<(),i64>{
        self.reserve_regions(1,available)
    }
    pub(super) fn reserve_regions(&mut self,extra:usize,available:u64)->Result<(),i64>{
        use soso_abi as abi;
        let minimum=self.regions.len().checked_add(extra).ok_or(-abi::ENOMEM)?;
        if minimum<=self.regions.capacity(){return Ok(());}
        if Self::storage_pages_for(minimum)>available{return Err(-abi::ENOMEM);}
        let preferred=self.regions.capacity().saturating_mul(2).max(minimum);
        let capacity=if Self::storage_pages_for(preferred)<=available{preferred}else{minimum};
        let mut next=Vec::new();
        next.try_reserve_exact(capacity).map_err(|_|-abi::ENOMEM)?;
        if Self::storage_pages_for(next.capacity())>available{return Err(-abi::ENOMEM);}
        next.append(&mut self.regions);
        self.regions=next;
        Ok(())
    }
}

#[cfg(feature="v12-test-root")]
pub(super) fn mmap_budget_diagnostic()->Result<(),&'static str>{
    let mut book=MmapBook{regions:Vec::new(),next:soso_abi::MMAP_BASE,revision:0};
    if book.reserve_region(0)!=Err(-soso_abi::ENOMEM) || book.storage_pages()!=0{
        return Err("mmap zero budget");
    }
    book.reserve_region(1).map_err(|_|"mmap initial budget")?;
    let capacity=book.regions.capacity();
    if capacity==0 || book.storage_pages()!=1{return Err("mmap capacity charge");}
    for n in 0..capacity{
        book.regions.push(MmapRegion{virt_start:soso_abi::MMAP_BASE+n as u64*4096,len:4096,
            inode:0,file_offset:0,file_len:0,writable:true,exec:false,sin_acceso:false,
            shm_id:0,v12_snapshot:false});
    }
    if book.reserve_region(0)!=Err(-soso_abi::ENOMEM) || book.regions.len()!=capacity{
        return Err("mmap denied growth preserves entries");
    }
    book.reserve_region(1).map_err(|_|"mmap admitted growth")?;
    if book.regions.len()!=capacity || book.regions.capacity()<=capacity{
        return Err("mmap admitted growth preserves entries");
    }

    // Overlapping regions are legal (the last region wins). A protection
    // edit may split MORE than two entries; charge the exact worst growth.
    let base=soso_abi::MMAP_BASE;
    let mut book=MmapBook{regions:Vec::new(),next:base,revision:0};
    book.reserve_regions(3,1).map_err(|_|"mmap split fixture reserve")?;
    for inode in [1,2,3]{
        book.regions.push(MmapRegion{virt_start:base,len:3*4096,inode,file_offset:4096,
            file_len:4*4096,writable:true,exec:false,sin_acceso:false,shm_id:0,v12_snapshot:false});
    }
    let extra=mmap::edit_growth(&book.regions,base+4096,4096,true).ok_or("mmap split growth")?;
    if extra!=6{return Err("mmap split underestimated overlap");}
    if book.reserve_regions(extra,0)!=Err(-soso_abi::ENOMEM) || book.regions.len()!=3{
        return Err("mmap split denial");
    }
    book.reserve_regions(extra,1).map_err(|_|"mmap split admission")?;
    let allocated=book.regions.capacity();
    if !mmap::split_prot(&mut book.regions,base+4096,4096,false,false,false) ||
        book.regions.len()!=9 || book.regions.capacity()!=allocated{
        return Err("mmap split allocation");
    }
    let selected=mmap::find_region(&book.regions,base+4096).ok_or("mmap overlap lost")?;
    if selected.inode!=3 || selected.writable || selected.file_offset!=8192{
        return Err("mmap overlap semantics");
    }
    if mmap::edit_growth(&book.regions,base,3*4096,false)!=Some(0) ||
        !mmap::remove_region(&mut book.regions,base,3*4096) ||
        !book.regions.is_empty() || book.regions.capacity()!=allocated{
        return Err("mmap full removal must not grow");
    }
    // A real private tree. A fresh address space owns one PML4, then
    // needs three more table frames and one payload for its first leaf.
    let space=AddrSpace::new().ok_or("page table diagnostic space")?;
    let va=(1u64<<30)-4096;
    if space.accounted_pages()!=1 || space.range_table_pages(va,8192)!=Some(5) ||
        space.range_table_pages(va-4096,8192)!=Some(3){
        return Err("page table range cost");
    }
    if space.ensure_mapped_budgeted(va,UserProt::Rw,3).is_some() ||
        space.accounted_pages()!=1 || space.is_mapped(va){
        return Err("page table budget denial");
    }
    space.ensure_mapped_budgeted(va,UserProt::Rw,4).ok_or("page table first leaf")?;
    if space.accounted_pages()!=5 || space.paginas()!=1 ||
        space.range_table_pages(va,8192)!=Some(2){
        return Err("page table first leaf accounting");
    }
    space.ensure_mapped_budgeted(va+4096,UserProt::Rw,3).ok_or("page table boundary leaf")?;
    if space.accounted_pages()!=8 || space.paginas()!=2 ||
        space.range_table_pages(va,8192)!=Some(0){
        return Err("page table boundary accounting");
    }
    // Same 2 MiB table: a further leaf needs only its own frame.
    space.ensure_mapped_budgeted(va+8192,UserProt::Rw,1).ok_or("page table reuse")?;
    if space.accounted_pages()!=9 || space.paginas()!=3{
        return Err("page table reuse accounting");
    }
    let start=va+3*4096;
    let before=space.accounted_pages();
    if space.map_fresh_range_budgeted(start,8192,UserProt::Rw,1).is_some() ||
        space.accounted_pages()!=before || space.is_mapped(start){
        return Err("eager range denied");
    }
    space.map_fresh_range_budgeted(start,8192,UserProt::Rw,2).ok_or("eager range admitted")?;
    if space.accounted_pages()!=before+2 ||
        space.map_fresh_range_budgeted(start,8192,UserProt::Rw,10).is_some() ||
        space.accounted_pages()!=before+2{
        return Err("eager range must not adopt existing leaves");
    }
    // Detach one path across the 1 GiB boundary. Its sibling must
    // remain mapped and charged. Then remove the remaining leaves and
    // their private tables, preserving the root for reuse.
    space.unmap_range(va,4096);
    if space.is_mapped(va) || !space.is_mapped(va+4096) ||
        space.paginas()!=4 || space.accounted_pages()!=8{
        return Err("page table prune sibling");
    }
    space.unmap_range(va+4096,4*4096);
    if space.paginas()!=0 || space.accounted_pages()!=1 ||
        space.range_table_pages(va,8192)!=Some(5){
        return Err("page table prune empty tree");
    }
    space.ensure_mapped_budgeted(va,UserProt::Rw,4).ok_or("page table remap after prune")?;
    if space.accounted_pages()!=5{return Err("page table prune remap accounting");}
    space.set_prot(va,4096,UserProt::R,false).ok_or("eviction RO fixture")?;
    let phys=space.reclaim_identity(va,false).ok_or("eviction physical identity")?;
    if !space.evict_page_if_identity(va,false,phys) || space.is_mapped(va) ||
        space.paginas()!=0 || space.accounted_pages()!=1{
        return Err("eviction must prune empty private tables");
    }
    space.ensure_mapped_budgeted(va,UserProt::Rw,4).ok_or("refault after table eviction")?;
    if space.accounted_pages()!=5{return Err("refault table accounting");}
    // Never switch CR3 to this disposable tree.
    drop(space);
    super::elf::tls::retirement_diagnostic()?;
    Ok(())
}

struct AddrSpaceInner {
    id: u64,
    pml4: PhysFrame,
    // Serializes page-table operations within this address space.
    page_tables: Mutex<()>,
    // Own PML4 plus every allocated user intermediate table. The
    // kernel-shared upper entries are not charged to this address space.
    table_pages:AtomicU64,
    mmap: Mutex<MmapBook>,
    // Published under the mmap lock. PROCS accounting must not acquire
    // that lock from a fault/reclaim path which may already own it.
    mmap_pages: AtomicU64,
    brk: Mutex<Brk>,
    /// Páginas de usuario vivas en este espacio (socker C1: tope de memoria).
    /// Se suma en cada mapeo nuevo y se resta en cada desmapeo; vale 0 cuando
    /// el proceso no tiene contenedor con tope, pero se mantiene igual porque
    /// el tope se aplica por proceso hijo (heredado) y el padre debe poder
    /// saber cuánto ocupa ya el espacio al crear el proceso.
    paginas: AtomicU64,
    /// Inodo del ELF que se carga bajo demanda (0 si se leyó entero); se
    /// retiene en el VFS para que reemplazar el fichero no lo deje sin páginas.
    inodo_elf: AtomicU64,
    linux_abi: AtomicBool,
    v12_executable: AtomicBool,
    elf_tls: Mutex<Option<super::elf::tls::Layout>>,
    tls_metadata_pages:AtomicU64,
    runtime_libraries: Mutex<super::elf::RuntimeLibraries>,
}

impl Drop for AddrSpaceInner {
    fn drop(&mut self) {
        // Sus búferes de GPU (se liberan en diferido: ver `gpu::espacio_muerto`).
        #[cfg(feature = "drv-gpu-nvidia")]
        crate::drivers::gpu::espacio_muerto(self.id);
        crate::vfs::soltar_inodo(*self.inodo_elf.get_mut());
        // Last Arc owner: no concurrent mmap reader exists. Teardown
        // must not allocate a temporary region list while handling OOM.
        // Do not hold the mmap lock across SHM/frame retirement.
        let pml4=self.pml4;
        for r in self.mmap.get_mut().regions.iter().filter(|r|r.shm_id!=0){
            let _=unmap_keep_frames(pml4,r.virt_start,r.len);
            super::shm::drop_ref(r.shm_id);
        }
        super::shm::owner_gone(self.id);
        // El CR3 activo NO debe ser este espacio.
        free_user_tree(self.pml4);
    }
}

/// Espacio de direcciones clonable (hilos del mismo proceso).
#[derive(Clone)]
pub struct AddrSpace {
    inner: Arc<AddrSpaceInner>,
}

/// Referencia que no mantiene vivo el espacio. La cola de reclaim guarda una por
/// página: con `AddrSpace` (un `Arc`) el espacio de un proceso muerto no se
/// liberaba hasta que la presión de memoria desalojara sus páginas una a una
/// (~27 MiB por cada `rustc`, y cientos de MB retenidos hasta entonces).
#[derive(Clone)]
pub struct WeakAddrSpace {
    inner: alloc::sync::Weak<AddrSpaceInner>,
}

impl WeakAddrSpace {
    pub fn upgrade(&self) -> Option<AddrSpace> {
        self.inner.upgrade().map(|inner| AddrSpace { inner })
    }

    pub fn vivo(&self) -> bool {
        self.inner.strong_count() > 0
    }
}

// x86_64's mapper requests only intermediate page-table frames through
// this allocator. Count even tables left behind by a failed leaf install;
// they remain charged until detached by pruning or address-space teardown.
struct TableFrames<'a,A>{allocator:&'a mut A,pages:&'a AtomicU64}
unsafe impl<A:FrameAllocator<Size4KiB>> FrameAllocator<Size4KiB> for TableFrames<'_,A>{
    fn allocate_frame(&mut self)->Option<PhysFrame>{
        let frame=self.allocator.allocate_frame()?;
        self.pages.fetch_add(1,Ordering::AcqRel);
        Some(frame)
    }
}

fn table_mut(frame: PhysFrame) -> &'static mut PageTable {
    unsafe { &mut *mm::phys_to_virt(frame.start_address().as_u64()).as_mut_ptr() }
}

/// Si `va` está en una página de 2 MiB, dice si es escribible.
fn huge_leaf(mapper: &OffsetPageTable<'_>, va: u64) -> Option<bool> {
    use x86_64::structures::paging::mapper::{MappedFrame, TranslateResult};
    match mapper.translate(VirtAddr::new(va)) {
        TranslateResult::Mapped { frame: MappedFrame::Size2MiB(_), flags, .. } =>
            Some(flags.contains(PageTableFlags::WRITABLE)),
        _ => None,
    }
}

/// Desmapea un rango de usuario sin devolver los frames físicos (p. ej. shm).
/// Devuelve cuántas páginas de 4 KiB (las de 2 MiB cuentan 512) desmapeó.
fn unmap_keep_frames(pml4: PhysFrame, start: u64, len: u64) -> u64 {
    const HUGE: u64 = 2 * 1024 * 1024;
    let phys_offset = mm::phys_to_virt(0);
    let mut mapper = unsafe { OffsetPageTable::new(table_mut(pml4), phys_offset) };
    let end = start + len;
    let mut va = start & !0xfff;
    let mut n: u64 = 0;
    while va < end {
        if va % HUGE == 0 && va + HUGE <= end {
            let page2m = Page::<Size2MiB>::containing_address(VirtAddr::new(va));
            if let Ok((_, flush)) = mapper.unmap(page2m) {
                flush.flush();
                n += 512;
                va += HUGE;
                continue;
            }
        }
        let page = Page::<Size4KiB>::containing_address(VirtAddr::new(va));
        if let Ok((_, flush)) = mapper.unmap(page) {
            flush.flush();
            n += 1;
        }
        va += 4096;
    }
    n
}

fn free_user_tree(pml4: PhysFrame) {
    // The last Arc guarantees no CPU still executes this CR3. However,
    // a completed context switch is not an allocator reuse permission:
    // use the same SMP retirement barrier for every detached private
    // table and payload, including the root. Shared kernel entries and
    // shared payload already detached by the SHM path are not retired.
    let mut batch=mm::reclaim::RetirementBatch::new();
    let l4=table_mut(pml4);
    for l4e in l4.iter_mut().take(1).filter(|e|!e.is_unused()){
        let f3=PhysFrame::containing_address(l4e.addr());
        let l3=table_mut(f3);
        for l3e in l3.iter_mut().filter(|e|!e.is_unused()){
            let f2=PhysFrame::containing_address(l3e.addr());
            let l2=table_mut(f2);
            for l2e in l2.iter_mut().filter(|e|!e.is_unused()){
                let frame=PhysFrame::containing_address(l2e.addr());
                if l2e.flags().contains(PageTableFlags::HUGE_PAGE){
                    l2e.set_unused();
                    batch.push(frame,true);
                    continue;
                }
                let l1=table_mut(frame);
                for l1e in l1.iter_mut().filter(|e|!e.is_unused()){
                    let leaf=PhysFrame::containing_address(l1e.addr());
                    l1e.set_unused();
                    batch.push(leaf,false);
                }
                l2e.set_unused();
                batch.push(frame,false);
            }
            l3e.set_unused();
            batch.push(f2,false);
        }
        l4e.set_unused();
        batch.push(f3,false);
    }
    // No access to this tree after the final retirement batch.
    batch.push(pml4,false);
}

impl AddrSpace {
    /// PML4 nuevo con las entradas del kernel copiadas, EXCEPTO la 0: ahí
    /// vive el usuario (todo < 512 GiB).
    pub fn new() -> Option<Self> {
        let id = super::allocate_identity(&NEXT_ADDR_SPACE_ID)?;
        let frame = mm::FRAME_ALLOC.get()?.lock().allocate_frame()?;
        let dst = table_mut(frame);
        dst.zero();
        let src = table_mut(mm::kernel_pml4());
        for i in 1..512 {
            if !src[i].is_unused() {
                dst[i] = src[i].clone();
            }
        }
        Some(Self {
            inner: Arc::new(AddrSpaceInner {
                id,
                pml4: frame,
                page_tables: Mutex::new(()),
                table_pages:AtomicU64::new(1),
                mmap: Mutex::new(MmapBook {
                    regions: Vec::new(),
                    next: soso_abi::MMAP_BASE,
                    revision: 0,
                }),
                mmap_pages: AtomicU64::new(0),
                brk: Mutex::new(Brk::default()),
                inodo_elf: AtomicU64::new(0),
                linux_abi: AtomicBool::new(false),
                v12_executable: AtomicBool::new(false),
                elf_tls: Mutex::new(None),
                tls_metadata_pages:AtomicU64::new(0),
                runtime_libraries: Mutex::new(super::elf::RuntimeLibraries::new()),
                paginas: AtomicU64::new(0),
            }),
        })
    }

    pub fn dlopen(&self, name: &str, data: Vec<u8>) -> Result<u64, &'static str> {
        self.inner.runtime_libraries.lock().open(self,name,data)
    }
    pub fn dlsym(&self, handle: u64, name: &str) -> Result<u64, &'static str> {
        self.inner.runtime_libraries.lock().symbol(handle,name)
    }
    pub fn dlclose(&self, handle: u64) -> Result<(), &'static str> {
        self.inner.runtime_libraries.lock().close(handle)
    }

    /// Set only while constructing a new executable address space.
    pub(crate) fn set_v12_executable(&self) {
        self.inner.v12_executable.store(true, Ordering::Release);
    }

    pub(crate) fn is_v12_executable(&self) -> bool {
        self.inner.v12_executable.load(Ordering::Acquire)
    }

    pub(crate) fn set_linux_abi(&self) {
        self.inner.linux_abi.store(true, Ordering::Release);
    }

    pub(crate) fn is_linux_abi(&self) -> bool {
        self.inner.linux_abi.load(Ordering::Acquire)
    }

    pub fn install_elf_tls(&self, layout: super::elf::tls::Layout) -> Option<u64> {
        let mut state = self.inner.elf_tls.lock();
        if state.is_some() { return None; }
        *state = Some(layout);
        let layout=state.as_mut()?;
        let result=layout.allocate(self);
        self.inner.tls_metadata_pages.store(layout.storage_pages(),Ordering::Release);
        result
    }

    pub(super) fn new_thread_tls_budgeted(&self,tid:u64,inherited:u64,available:u64)->Option<u64>{
        let mut state=self.inner.elf_tls.lock();
        match state.as_mut(){
            Some(layout)=>{
                let result=layout.allocate_thread(self,tid,available);
                self.inner.tls_metadata_pages.store(layout.storage_pages(),Ordering::Release);
                result
            },
            None=>Some(inherited),
        }
    }

    pub(super) fn release_thread_tls(&self,tid:u64){
        let mut state=self.inner.elf_tls.lock();
        if let Some(layout)=state.as_mut(){
            layout.release_thread(self,tid);
            self.inner.tls_metadata_pages.store(layout.storage_pages(),Ordering::Release);
        }
    }

    pub fn has_elf_tls(&self) -> bool {
        self.inner.elf_tls.lock().is_some()
    }

    /// Fija el `brk` inicial al cargar un ejecutable; por debajo no baja.
    pub fn fijar_brk(&self, inicio: u64) {
        *self.inner.brk.lock() = Brk { actual: inicio, minimo: inicio };
    }

    pub fn brk(&self) -> u64 {
        self.inner.brk.lock().actual
    }

    /// Mueve el `brk` de forma atómica entre hilos. `f` recibe `(actual,
    /// mínimo)` y devuelve el nuevo; si falla, no cambia. Devuelve el anterior.
    ///
    /// `f` corre con el candado cogido: puede mapear páginas, pero no volver a
    /// pedir el `brk`. Orden de candados: `PROCS` → `brk` → marcos.
    pub fn mover_brk(&self, f: impl FnOnce(u64, u64) -> Result<u64, i64>) -> Result<u64, i64> {
        let mut brk = self.inner.brk.lock();
        let anterior = brk.actual;
        brk.actual = f(anterior, brk.minimo)?;
        Ok(anterior)
    }

    /// Si alguien más tiene este espacio (otro hilo): sus CPUs pueden guardar
    /// traducciones que un `invlpg` local no quita.
    pub fn compartido(&self) -> bool {
        Arc::strong_count(&self.inner) > 1
    }

    pub fn with_mmap_mut<R>(&self, f: impl FnOnce(&mut MmapBook) -> R) -> R {
        let mut book = self.inner.mmap.lock();
        // Conservatively invalidate snapshots even for callers using this
        // mutable API for inspection. Never reuse a previous revision.
        book.revision = book.revision.checked_add(1).expect("mmap revision exhausted");
        let result=f(&mut book);
        self.inner.mmap_pages.store(book.storage_pages(),Ordering::Release);
        result
    }

    pub(super) fn mmap_fault_snapshot(&self, addr: u64) -> Option<(MmapRegion, u64)> {
        let book = self.inner.mmap.lock();
        Some((mmap::find_region(&book.regions, addr)?.clone(), book.revision))
    }

    pub(super) fn with_mmap_revision<R>(&self, revision: u64, f: impl FnOnce(&MmapBook) -> R) -> Option<R> {
        let book = self.inner.mmap.lock();
        if book.revision != revision { return None; }
        // Keep the region book stable during the PTE installation.
        // The callback must not reenter the mmap book or perform I/O.
        Some(f(&book))
    }

    pub fn find_mmap_region(&self, addr: u64) -> Option<MmapRegion> {
        let book = self.inner.mmap.lock();
        mmap::find_region(&book.regions, addr).cloned()
    }

    fn pml4(&self) -> PhysFrame {
        self.inner.pml4
    }

    pub fn downgrade(&self) -> WeakAddrSpace {
        WeakAddrSpace { inner: Arc::downgrade(&self.inner) }
    }

    /// Dirección física del PML4 (clave para futex compartidos entre hilos).
    pub fn pml4_phys(&self) -> u64 {
        self.inner.pml4.start_address().as_u64()
    }

    pub fn id(&self) -> u64 {
        self.inner.id
    }

    /// Páginas de usuario actualmente mapeadas en este espacio (4 KiB; las
    /// de 2 MiB cuentan 512). Es el contador del tope de memoria de socker
    /// (C1): lo lee el kernel antes de admitir un mapeo nuevo, y lo
    /// mantienen `map_page*`/`unmap_range*`/`evict_page`. No incluye las
    /// páginas de las tablas; accounted_pages añade su coste privado.
    pub fn paginas(&self) -> u64 {
        self.inner.paginas.load(Ordering::Relaxed)
    }

    // Count actual private intermediate tables including empty retained
    // ones. Read atomically; PROCS never acquires the page-table lock for
    // accounting, which would invert the reclaim path's lock order.
    pub(super) fn accounted_pages(&self)->u64{
        self.paginas().saturating_add(self.inner.mmap_pages.load(Ordering::Acquire))
            .saturating_add(self.inner.table_pages.load(Ordering::Acquire))
            .saturating_add(self.inner.tls_metadata_pages.load(Ordering::Acquire))
    }

    /// Detach only empty, private intermediate tables on a user path.
    /// Caller holds page_tables and has dropped every mutable mapper.
    /// Parent entries are cleared before issuing the retirement ticket.
    /// Never free a table merely because it has no PRESENT leaf: a
    /// nonzero non-present entry is also considered occupied.
    fn prune_empty_path_locked(&self,va:u64,batch:&mut mm::reclaim::RetirementBatch){
        if va>=USER_MAX{return;}
        fn private_table(e:&x86_64::structures::paging::page_table::PageTableEntry)->Option<PhysFrame>{
            let flags=e.flags();
            if e.is_unused() || !flags.contains(PageTableFlags::PRESENT | PageTableFlags::USER_ACCESSIBLE) ||
                flags.intersects(PageTableFlags::HUGE_PAGE | PageTableFlags::GLOBAL){
                return None;
            }
            Some(PhysFrame::containing_address(e.addr()))
        }
        let l4=&mut table_mut(self.pml4())[0];
        let Some(f3)=private_table(l4) else{return;};
        let t3=table_mut(f3);
        let l3=&mut t3[((va>>30)&511) as usize];
        if let Some(f2)=private_table(l3){
            let t2=table_mut(f2);
            let l2=&mut t2[((va>>21)&511) as usize];
            if let Some(f1)=private_table(l2){
                if table_mut(f1).iter().all(|e|e.is_unused()){
                    l2.set_unused();
                    batch.push(f1,false);
                    self.inner.table_pages.fetch_sub(1,Ordering::AcqRel);
                }
            }
            if t2.iter().all(|e|e.is_unused()){
                l3.set_unused();
                batch.push(f2,false);
                self.inner.table_pages.fetch_sub(1,Ordering::AcqRel);
            }
        }
        if t3.iter().all(|e|e.is_unused()){
            l4.set_unused();
            batch.push(f3,false);
            self.inner.table_pages.fetch_sub(1,Ordering::AcqRel);
        }
    }

    fn prune_empty_range_locked(&self,start:u64,end:u64,batch:&mut mm::reclaim::RetirementBatch){
        // Visit each affected L1 table at most once, even for large unmaps.
        let mut va=start;
        while va<end{
            self.prune_empty_path_locked(va,batch);
            va=((va>>21)+1)<<21;
        }
    }

    /// Exact additional frames for a missing leaf, under page_tables lock.
    /// No table walk beyond an unused or huge parent. User addresses
    /// occupy L4[0]; a shared kernel entry is never admitted here.
    fn missing_tables_locked(&self,va:u64,huge:bool)->Option<u64>{
        if va>=USER_MAX{return None;}
        let l4=&table_mut(self.pml4())[0];
        if l4.is_unused(){return Some(if huge{2}else{3});}
        if !l4.flags().contains(PageTableFlags::PRESENT) || l4.flags().contains(PageTableFlags::HUGE_PAGE){return None;}
        let l3=&table_mut(PhysFrame::containing_address(l4.addr()))[((va>>30)&511) as usize];
        if l3.is_unused(){return Some(if huge{1}else{2});}
        if !l3.flags().contains(PageTableFlags::PRESENT) || l3.flags().contains(PageTableFlags::HUGE_PAGE){return None;}
        let l2=&table_mut(PhysFrame::containing_address(l3.addr()))[((va>>21)&511) as usize];
        if huge{return if l2.is_unused(){Some(0)}else{None};}
        if l2.is_unused(){return Some(1);}
        if !l2.flags().contains(PageTableFlags::PRESENT) || l2.flags().contains(PageTableFlags::HUGE_PAGE){return None;}
        Some(0)
    }

    /// Exact upper-tree growth for a contiguous 4 KiB mapping range.
    /// Count each missing table only once, including across 1 GiB and
    /// 2 MiB boundaries. PROCS callers serialize subsequent installs.
    pub(super) fn range_table_pages(&self,start:u64,len:u64)->Option<u64>{
        if start%4096!=0 || len%4096!=0{return None;}
        let end=start.checked_add(len)?;
        if end>USER_MAX{return None;}
        let _tables=self.inner.page_tables.lock();
        let mut va=start;
        let mut total=0u64;let mut l4=false;let mut last_l3=None;
        while va<end{
            let missing=self.missing_tables_locked(va,false)?;
            if missing>=3 && !l4{total=total.checked_add(1)?;l4=true;}
            let l3=va>>30;
            if missing>=2 && last_l3!=Some(l3){
                total=total.checked_add(1)?;last_l3=Some(l3);
            }
            if missing>=1{total=total.checked_add(1)?;}
            va=((va>>21)+1)<<21;
        }
        Some(total)
    }

    /// Suma (o resta, si `resta`) páginas al contador. Saturante hacia abajo:
    /// un desmapeo doble no debe dejar un contador negativo que parezca
    /// hueco libre.
    fn paginas_suma(&self, n: u64, resta: bool) {
        if resta {
            let mut cur = self.inner.paginas.load(Ordering::Relaxed);
            loop {
                let nuevo = cur.saturating_sub(n);
                match self.inner.paginas.compare_exchange_weak(
                    cur,
                    nuevo,
                    Ordering::Relaxed,
                    Ordering::Relaxed,
                ) {
                    Ok(_) => break,
                    Err(v) => cur = v,
                }
            }
        } else {
            self.inner.paginas.fetch_add(n, Ordering::Relaxed);
        }
    }

    /// Este espacio lee su ELF de `ino` bajo demanda (ver `vfs::retener_inodo`).
    pub fn retener_elf(&self, ino: u64) {
        if self.inner.inodo_elf.swap(ino, Ordering::AcqRel) == 0 {
            crate::vfs::retener_inodo(ino);
        }
    }

    pub fn mapper(&self) -> OffsetPageTable<'static> {
        let phys_offset = mm::phys_to_virt(0);
        unsafe { OffsetPageTable::new(table_mut(self.pml4()), phys_offset) }
    }

    /// Mapea (si no lo está ya) la página de `va` con un frame nuevo a
    /// cero. Devuelve el frame que la respalda.
    pub fn ensure_mapped(&self, va: u64) -> Option<PhysFrame> {
        self.ensure_mapped_prot(va, UserProt::Rw)
    }

    pub fn ensure_mapped_prot(&self, va: u64, prot: UserProt) -> Option<PhysFrame> {
        self.ensure_mapped_budgeted(va,prot,u64::MAX)
    }
    pub(super) fn ensure_mapped_budgeted(&self,va:u64,prot:UserProt,available:u64)->Option<PhysFrame>{
        if va>=USER_MAX{return None;}
        let _tables = self.inner.page_tables.lock();
        let page = Page::<Size4KiB>::containing_address(VirtAddr::new(va));
        // Do not keep a mutable mapper alive across a raw table walk.
        if let Ok(frame)=self.mapper().translate_page(page){return Some(frame);}
        if self.missing_tables_locked(va,false)?.checked_add(1)? > available{return None;}
        let mut mapper=self.mapper();
        let mut fa = mm::FRAME_ALLOC.get()?.lock();
        let frame = fa.allocate_frame()?;
        unsafe {
            mm::phys_to_virt(frame.start_address().as_u64())
                .as_mut_ptr::<[u8; 4096]>()
                .write([0; 4096]);
            if mapper.map_to_with_table_flags(
                page, frame, prot.leaf_flags(), PARENT_FLAGS, &mut TableFrames{allocator:&mut *fa,pages:&self.inner.table_pages},
            ).is_err() {
                // No leaf was installed. Return the data frame even if
                // allocation of an intermediate page table failed.
                fa.deallocate_frame(frame);
                return None;
            }
            // .ignore() descartaba el flush; la página nueva no la ha tocado
            // ningún otro core, así que no hay TLB que purgar.
        }
        self.paginas_suma(1, false);
        Some(frame)
    }

    /// Admit and materialize an entirely fresh contiguous range. Caller
    /// serializes address-space mutations (PROCS or a private unpublished
    /// space). No existing leaf can be adopted or retired by this helper.
    /// On failure detach only the prefix installed here and prune empty
    /// private tables, including those allocated by the failed install.
    pub(super) fn map_fresh_range_budgeted(&self,start:u64,len:u64,prot:UserProt,available:u64)->Option<()>{
        if start==0 || start%4096!=0 || len%4096!=0{return None;}
        let end=start.checked_add(len)?;
        if end>USER_MAX{return None;}
        if len==0{return Some(());}
        let tables=self.range_table_pages(start,len)?;
        let cost=(len/4096).checked_add(tables)?;
        if cost>available || cost>mm::FRAME_ALLOC.get()?.lock().free_frames() as u64{return None;}
        if (start..end).step_by(4096).any(|va|self.is_mapped(va)){return None;}
        let mut room=available;
        let mut va=start;
        while va<end{
            let before=self.inner.table_pages.load(Ordering::Acquire);
            if self.ensure_mapped_budgeted(va,prot,room).is_none(){
                self.unmap_range(start,va-start);
                let _tables=self.inner.page_tables.lock();
                let mut batch=mm::reclaim::RetirementBatch::new();
                self.prune_empty_path_locked(va,&mut batch);
                return None;
            }
            let growth=self.inner.table_pages.load(Ordering::Acquire).saturating_sub(before);
            room=room.saturating_sub(1+growth);
            va+=4096;
        }
        Some(())
    }

    /// Lee `out.len()` bytes desde `va` del espacio.
    pub fn read(&self, va: u64, out: &mut [u8]) -> Option<()> {
        self.read_locked_copy(va, out, false)
    }

    pub(crate) fn read_user(&self, va: u64, out: &mut [u8]) -> Option<()> {
        self.read_locked_copy(va, out, true)
    }

    fn read_locked_copy(&self, va: u64, out: &mut [u8], user_checked: bool) -> Option<()> {
        let _tables = self.inner.page_tables.lock();
        if user_checked && !self.range_ok_locked(va, out.len() as u64, false) {
            return None;
        }
        let mapper = self.mapper();
        let mut off = 0usize;
        while off < out.len() {
            let src = va + off as u64;
            let phys = mapper.translate_addr(VirtAddr::new(src))?;
            let in_page = (4096 - (src % 4096)) as usize;
            let n = in_page.min(out.len() - off);
            unsafe {
                core::ptr::copy_nonoverlapping(
                    mm::phys_to_virt(phys.as_u64()).as_ptr(),
                    out[off..].as_mut_ptr(),
                    n,
                );
            }
            off += n;
        }
        Some(())
    }

    /// Físicas de las páginas que respaldan `[va, va+len)`, en orden, para que un
    /// dispositivo pueda leerlas por DMA sin que la CPU las copie.
    ///
    /// `va` y `len` han de ser múltiplos de página: quien vaya a mapear esto en el
    /// espacio de la GPU no puede hacer nada con media página. Devuelve `None` si
    /// no cabe en `out` o si algo del rango no está mapeado — y ahí es
    /// responsabilidad del llamante haberlo materializado antes
    /// (`user_range_ok_bulk`) y tenerlo fijado mientras el DMA lo lee.
    #[cfg_attr(not(feature = "lxdde"), allow(dead_code))]
    pub fn phys_pages(&self, va: u64, len: u64, out: &mut [u64]) -> Option<usize> {
        let _tables = self.inner.page_tables.lock();
        if va % 4096 != 0 || len % 4096 != 0 || len == 0
            || !self.range_ok_locked(va, len, false)
        {
            return None;
        }
        let n = usize::try_from(len / 4096).ok()?;
        if n > out.len() {
            return None;
        }
        let mapper = self.mapper();
        for (i, slot) in out[..n].iter_mut().enumerate() {
            let p = mapper.translate_addr(VirtAddr::new(va + (i as u64) * 4096))?;
            *slot = p.as_u64();
        }
        Some(n)
    }

    /// Escribe `data` en `va` del espacio (sin necesidad de activarlo).
    pub fn write(&self, va: u64, data: &[u8]) -> Option<()> {
        self.write_locked_copy(va, data, false)
    }

    pub(crate) fn write_user(&self, va: u64, data: &[u8]) -> Option<()> {
        self.write_locked_copy(va, data, true)
    }

    fn write_locked_copy(&self, va: u64, data: &[u8], user_checked: bool) -> Option<()> {
        let _tables = self.inner.page_tables.lock();
        if user_checked && !self.range_ok_locked(va, data.len() as u64, true) {
            return None;
        }
        let mapper = self.mapper();
        let mut off = 0usize;
        while off < data.len() {
            let dst = va + off as u64;
            let phys = mapper.translate_addr(VirtAddr::new(dst))?;
            let in_page = (4096 - (dst % 4096)) as usize;
            let n = in_page.min(data.len() - off);
            unsafe {
                core::ptr::copy_nonoverlapping(
                    data[off..].as_ptr(),
                    mm::phys_to_virt(phys.as_u64()).as_mut_ptr(),
                    n,
                );
            }
            off += n;
        }
        Some(())
    }

    /// Mapea una página de usuario con el frame dado.
    pub fn map_page(&self, va: u64, frame: PhysFrame, prot: UserProt) -> Option<()> {
        if va>=USER_MAX{return None;}
        let _tables = self.inner.page_tables.lock();
        let page = Page::<Size4KiB>::containing_address(VirtAddr::new(va));
        let mut mapper = self.mapper();
        let flags = prot.leaf_flags();
        unsafe {
            let replaced = mapper.unmap(page);
            if let Ok((old, flush)) = replaced {
                flush.flush();
                if old != frame {
                    crate::mm::reclaim::retire_frame(old, false);
                }
                self.paginas_suma(1, true);
                let mut fa = mm::FRAME_ALLOC.get()?.lock();
                mapper
                    .map_to_with_table_flags(page, frame, flags, PARENT_FLAGS, &mut TableFrames{allocator:&mut *fa,pages:&self.inner.table_pages})
                    .ok()?;
                self.paginas_suma(1, false);
                return Some(());
            }
            let mut fa = mm::FRAME_ALLOC.get()?.lock();
            mapper
                .map_to_with_table_flags(page, frame, flags, PARENT_FLAGS, &mut TableFrames{allocator:&mut *fa,pages:&self.inner.table_pages})
                .ok()?;
        }
        self.paginas_suma(1, false);
        Some(())
    }

    /// Install a new leaf without replacing or freeing an existing mapping.
    /// Caller serializes address-space mutations; on failure the supplied
    /// frame remains owned by the caller.
    #[cfg(feature = "v12-installed-root")]
    pub fn map_new_model_page(&self, va: u64, frame: PhysFrame) -> Option<()> {
        self.map_new_fault_page(va, frame, UserProt::R)
    }

    pub(super) fn map_new_fault_page(&self, va: u64, frame: PhysFrame, prot: UserProt) -> Option<()> {
        self.map_new_fault_page_budgeted(va,frame,prot,u64::MAX)
    }

    pub(super) fn map_new_fault_page_budgeted(&self,va:u64,frame:PhysFrame,prot:UserProt,available:u64)->Option<()>{
        if va == 0 || va % 4096 != 0
            || va.checked_add(4096).is_none_or(|end| end > USER_MAX)
        {
            return None;
        }
        let _tables = self.inner.page_tables.lock();
        let page = Page::<Size4KiB>::containing_address(VirtAddr::new(va));
        if !matches!(
            self.mapper().translate(VirtAddr::new(va)),
            x86_64::structures::paging::mapper::TranslateResult::NotMapped
        ) {
            return None;
        }
        if self.missing_tables_locked(va,false)?.checked_add(1)? > available{return None;}
        let mut mapper=self.mapper();
        let mut fa = mm::FRAME_ALLOC.get()?.lock();
        unsafe {
            mapper
                .map_to_with_table_flags(page, frame, prot.leaf_flags(), PARENT_FLAGS, &mut TableFrames{allocator:&mut *fa,pages:&self.inner.table_pages})
                .ok()?
                .flush();
        }
        self.paginas_suma(1, false);
        Some(())
    }

    /// Mapea una página de usuario de 2 MiB con el bloque físico dado.
    pub fn map_page_2m(&self, va: u64, frame: PhysFrame, prot: UserProt) -> Option<()> {
        self.map_page_2m_budgeted(va,frame,prot,u64::MAX)
    }

    pub(super) fn map_page_2m_budgeted(&self,va:u64,frame:PhysFrame,prot:UserProt,available:u64)->Option<()>{
        if va>=USER_MAX{return None;}
        let _tables = self.inner.page_tables.lock();
        let page = Page::<Size2MiB>::containing_address(VirtAddr::new(va));
        if self.missing_tables_locked(va,true)?.checked_add(512)? > available{return None;}
        let frame2m = PhysFrame::<Size2MiB>::containing_address(frame.start_address());
        let mut mapper = self.mapper();
        let flags = prot.leaf_flags();
        let mut fa = mm::FRAME_ALLOC.get()?.lock();
        unsafe {
            mapper
                .map_to_with_table_flags(page, frame2m, flags, PARENT_FLAGS, &mut TableFrames{allocator:&mut *fa,pages:&self.inner.table_pages})
                .ok()?.flush();
        }
        self.paginas_suma(512, false);
        Some(())
    }

    /// Desmapea una página ya mapeada y libera su frame, **sin** tocar el
    /// libro mmap (reclaim). El siguiente acceso vuelve a page-fault.
    pub(crate) fn reclaim_identity(&self, va: u64, is_2m: bool) -> Option<u64> {
        let _tables = self.inner.page_tables.lock();
        self.reclaim_identity_locked(va, is_2m)
    }

    fn reclaim_identity_locked(&self, va: u64, is_2m: bool) -> Option<u64> {
        use x86_64::structures::paging::mapper::TranslateResult;
        let mapper = self.mapper();
        let TranslateResult::Mapped { flags, .. } = mapper.translate(VirtAddr::new(va)) else {
            return None;
        };
        if !flags.contains(PageTableFlags::PRESENT | PageTableFlags::USER_ACCESSIBLE)
            || flags.intersects(PageTableFlags::WRITABLE | PageTableFlags::GLOBAL)
            || flags.contains(PageTableFlags::HUGE_PAGE) != is_2m
        {
            return None;
        }
        if is_2m {
            mapper.translate_page(Page::<Size2MiB>::containing_address(VirtAddr::new(va)))
                .ok().map(|frame| frame.start_address().as_u64())
        } else {
            mapper.translate_page(Page::<Size4KiB>::containing_address(VirtAddr::new(va)))
                .ok().map(|frame| frame.start_address().as_u64())
        }
    }

    pub fn evict_page(&self, va: u64, is_2m: bool) {
        let _tables = self.inner.page_tables.lock();
        self.evict_page_locked(va, is_2m);
    }

    pub(crate) fn evict_page_if_identity(&self, va: u64, is_2m: bool, phys: u64) -> bool {
        let _tables = self.inner.page_tables.lock();
        self.reclaim_identity_locked(va, is_2m) == Some(phys)
            && self.evict_page_locked(va, is_2m)
    }

    fn evict_page_locked(&self, va: u64, is_2m: bool) -> bool {
        // Retire the payload and newly empty private tables in one batch
        // after detaching all links. Never hold the allocator lock across
        // IPI delivery or a mutable mapper across the pruning walk.
        let mut mapper=self.mapper();
        let detached=if is_2m{
            let page=Page::<Size2MiB>::containing_address(VirtAddr::new(va));
            match mapper.unmap(page){
                Ok((frame,flush))=>{flush.flush();PhysFrame::containing_address(frame.start_address())},
                Err(_)=>return false,
            }
        }else{
            let page=Page::<Size4KiB>::containing_address(VirtAddr::new(va));
            match mapper.unmap(page){
                Ok((frame,flush))=>{flush.flush();frame},
                Err(_)=>return false,
            }
        };
        drop(mapper);
        let mut batch=mm::reclaim::RetirementBatch::new();
        batch.push(detached,is_2m);
        self.paginas_suma(if is_2m{512}else{1},true);
        self.prune_empty_path_locked(va,&mut batch);
        true
    }

    pub fn unmap_range_keep_frames(&self, start: u64, len: u64) {
        let _tables = self.inner.page_tables.lock();
        let Some(end)=start.checked_add(len) else{return;};
        if len==0 || end>USER_MAX{return;}
        let n = unmap_keep_frames(self.inner.pml4, start, len);
        self.paginas_suma(n, true);
        let mut batch=mm::reclaim::RetirementBatch::new();
        self.prune_empty_range_locked(start,end,&mut batch);
    }

    /// ¿Cae `va` en mitad de una página de 2 MiB de solo lectura? Desmapear
    /// desde o hasta ahí la suelta entera (ver `unmap_range`).
    pub(super) fn corta_huge_ro(&self, va: u64) -> bool {
        if va % (2 * 1024 * 1024) == 0 || va >= USER_MAX { return false; }
        let _tables = self.inner.page_tables.lock();
        huge_leaf(&self.mapper(), va) == Some(false)
    }

    /// Desmapea un rango de páginas (4 KiB o 2 MiB) y libera sus frames.
    ///
    /// Una página de 2 MiB cubierta **a medias** no se puede partir. Si es de
    /// solo lectura viene de un fichero y nadie la ha modificado: se suelta
    /// entera y lo que siga en el libro se relee al tocarlo. Si es escribible
    /// guarda datos privados y se conserva.
    pub fn unmap_range(&self, start: u64, len: u64) {
        let _tables = self.inner.page_tables.lock();
        const HUGE: u64 = 2 * 1024 * 1024;
        let mut mapper = self.mapper();
        let Some(end) = start.checked_add(len) else { return; };
        if len == 0 || end>USER_MAX { return; }
        let mut batch = crate::mm::reclaim::RetirementBatch::new();
        let first = start & !0xfff;
        let mut va = first;
        while va < end {
            // Basta mirarlo al entrar en cada tramo de 2 MiB.
            if va == first || va % HUGE == 0 {
                if let Some(writable) = huge_leaf(&mapper, va) {
                    let base = va & !(HUGE - 1);
                    let whole = base >= first && base + HUGE <= end;
                    if writable && !whole {
                        crate::klogln!("munmap: {va:#x} parte una página de 2 MiB escribible; se conserva");
                    } else {
                        let page2m = Page::<Size2MiB>::containing_address(VirtAddr::new(base));
                        if let Ok((frame, flush)) = mapper.unmap(page2m) {
                            flush.flush();
                            batch.push(PhysFrame::containing_address(frame.start_address()), true);
                            self.paginas_suma(512, true);
                        }
                    }
                    va = base + HUGE;
                    continue;
                }
            }
            let page = Page::<Size4KiB>::containing_address(VirtAddr::new(va));
            if let Ok((frame, flush)) = mapper.unmap(page) {
                flush.flush();
                batch.push(frame, false);
                self.paginas_suma(1, true);
            }
            va += 4096;
        }
        drop(mapper);
        self.prune_empty_range_locked(start,end,&mut batch);
    }

    /// ¿Está mapeada la página que contiene `va`?
    pub fn is_mapped(&self, va: u64) -> bool {
        let _tables = self.inner.page_tables.lock();
        use x86_64::structures::paging::mapper::TranslateResult;
        matches!(
            self.mapper().translate(VirtAddr::new(va & !0xfff)),
            TranslateResult::Mapped { .. }
        )
    }

    /// Traduce una dirección de usuario a flags de la PTE.
    /// `true` si todo el rango está mapeado para el usuario con los permisos
    /// pedidos. Toma el mutex de tablas de este espacio, sin adquirir PROCS.
    ///
    /// Existe porque tres caminos —`write` a pipe, `write` a socket y
    /// `read_timeout` de socket— usaban el puntero del usuario SIN comprobarlo, y
    /// un puntero ajeno hacía que el kernel copiase de esa dirección: pánico en
    /// ring 0 desde un proceso sin privilegios (comprobado en QEMU: `page fault
    /// accediendo a 0x7f00dead0000 … cs=0x8`). Y hace falta también al REANUDAR una
    /// escritura bloqueada: entre la entrada y el desbloqueo, otro hilo del proceso
    /// puede haber hecho `munmap` de ese rango.
    pub fn range_ok(&self, ptr: u64, len: u64, need_write: bool) -> bool {
        let _tables = self.inner.page_tables.lock();
        self.range_ok_locked(ptr, len, need_write)
    }

    fn range_ok_locked(&self, ptr: u64, len: u64, need_write: bool) -> bool {
        if len == 0 {
            return true;
        }
        if ptr == 0 || ptr.checked_add(len).is_none_or(|e| e > USER_MAX) {
            return false;
        }
        let mut page = ptr & !0xfff;
        while page < ptr + len {
            match self.translate_flags_locked(page) {
                Some(fl)
                    if fl.contains(PageTableFlags::PRESENT | PageTableFlags::USER_ACCESSIBLE)
                        && (!need_write || fl.contains(PageTableFlags::WRITABLE)) => {}
                _ => return false,
            }
            page += 4096;
        }
        true
    }

    pub fn translate_flags(&self, va: u64) -> Option<PageTableFlags> {
        let _tables = self.inner.page_tables.lock();
        self.translate_flags_locked(va)
    }

    fn translate_flags_locked(&self, va: u64) -> Option<PageTableFlags> {
        use x86_64::structures::paging::mapper::TranslateResult;
        match self.mapper().translate(VirtAddr::new(va)) {
            TranslateResult::Mapped { flags, .. } => Some(flags),
            _ => None,
        }
    }

    /// Cambia permisos de un rango ya mapeado (solo lectura ↔ lectura/escritura).
    /// Cambia los permisos de un rango ya reservado.
    ///
    /// `sin_acceso` (N-002) es el tercer estado: ni lectura ni escritura. Las
    /// páginas que ya estén mapeadas se **desmapean**, porque en x86 «sin
    /// acceso» es «no presente» y no un juego de bits de permiso.
    ///
    /// **Eso descarta su contenido**, y es una diferencia real con POSIX que
    /// conviene tener delante: volver a dar permisos deja la página a cero. Para
    /// lo que N-002 persigue —una guarda al pie de una pila, que nadie ha
    /// tocado— da igual; para usar `PROT_NONE` como candado temporal sobre
    /// datos, no.
    pub fn set_prot(&self, addr: u64, len: u64, prot: UserProt, sin_acceso: bool) -> Option<()> {
        if len == 0 {
            return Some(());
        }
        if addr == 0 || addr.checked_add(len).is_none_or(|e| e > USER_MAX) {
            return None;
        }
        let start = addr & !0xfff;
        let end = addr.checked_add(len)?;
        if self.with_mmap_mut(|book| book.regions.iter().any(|r|
            r.v12_snapshot && r.virt_start < end && r.virt_start.saturating_add(r.len) > start)) {
            return None;
        }
        let flags = if sin_acceso {
            PageTableFlags::empty()
        } else {
            prot.leaf_flags()
        };
        let end = addr.saturating_add(len);
        let mut va = addr & !0xfff;
        let _tables = self.inner.page_tables.lock();
        let mut mapper = self.mapper();
        while va < end {
            if !matches!(mapper.translate(VirtAddr::new(va)), x86_64::structures::paging::mapper::TranslateResult::Mapped { .. }) {
                // mmap perezoso: los permisos se aplican al fault-in vía
                // MmapRegion::writable / sin_acceso (que actualiza
                // `sys_mprotect`). Una guarda sobre una página nunca tocada no
                // cuesta ni un marco.
                va += 4096;
                continue;
            }
            let page = Page::<Size4KiB>::containing_address(VirtAddr::new(va));
            if sin_acceso {
                if let Ok((marco, flush)) = mapper.unmap(page) {
                    flush.flush();
                    // La página sale del espacio: deja de contar para el tope.
                    self.paginas_suma(1, true);
                    crate::mm::reclaim::retire_frame(marco, false);
                }
            } else {
                let flush = unsafe { mapper.update_flags(page, flags).ok()? };
                flush.flush();
            }
            va += 4096;
        }
        crate::arch::apic::tlb_shootdown_all();
        Some(())
    }

    /// Extiende una región anónima existente (mremap sin mover).
    ///
    /// Contrato (R9), igual que el de `mmap`/`munmap`: `addr` alineado a
    /// página, longitudes distintas de cero y ya redondeadas al alza por
    /// `sys_mremap`, `old_len` **exactamente** la longitud de la región y
    /// `new_len >= old_len` (encoger no está soportado).
    ///
    /// El intervalo se reserva bajo el candado del libro de regiones *antes*
    /// de materializarlo, y las páginas se piden con el candado suelto: el
    /// fault-in vuelve a entrar en el gestor de memoria y sostenerlo aquí
    /// era una reentrada esperando a ocurrir. Si algo falla a medias, el
    /// rollback devuelve la longitud anterior y retira solo las páginas que
    /// mapeó esta operación.
    pub fn grow_anon(&self, addr: u64, old_len: u64, new_len: u64) -> Option<u64> {
        if addr == 0 || addr & 0xfff != 0 {
            return None;
        }
        if old_len == 0 || new_len == 0 {
            return None;
        }
        if old_len & 0xfff != 0 || new_len & 0xfff != 0 {
            return None;
        }
        if new_len < old_len {
            return None;
        }
        let grow_end = addr.checked_add(new_len)?;
        if grow_end > soso_abi::MMAP_LIMIT {
            return None;
        }
        let start = addr.checked_add(old_len)?;
        // This path eagerly allocates physical pages, without reclaim.
        // Reject impossible growth before reserving VA or exhausting RAM
        // and filling the TLB retirement queue with a huge rollback.
        if new_len > old_len {
            let needed = (new_len - old_len) / 4096;
            if needed > mm::FRAME_ALLOC.get()?.lock().free_frames() as u64 {
                return None;
            }
        }

        // Fase 1 — validar y reservar. Mientras la región mida `new_len`,
        // `next_addr` no puede repartir nada del intervalo.
        {
            let mut book = self.inner.mmap.lock();
            let idx = book
                .regions
                .iter()
                .position(|r| r.virt_start == addr && r.inode == 0 && !r.v12_snapshot && r.len == old_len)?;
            for (i, r) in book.regions.iter().enumerate() {
                if i == idx {
                    continue;
                }
                let rend = r.virt_start.saturating_add(r.len);
                if start < rend && r.virt_start < grow_end {
                    crate::klogln!("mremap: {addr:#x} no crece a {grow_end:#x}: ocupa {:#x}+{:#x}", r.virt_start, r.len);
                    return None;
                }
            }
            if new_len == old_len {
                // No-op válido: la región existe y mide lo que dice.
                return Some(addr);
            }
            book.revision = book.revision.checked_add(1).expect("mmap revision exhausted");
            book.regions[idx].len = new_len;
            if book.next < grow_end {
                book.next = grow_end;
            }
        }

        // Fase 2 — materializar sin candado.
        let mut va = start;
        while va < grow_end {
            // Una página ya presente en el hueco significa que el mapa y el
            // libro no concuerdan: se aborta sin adoptarla ni liberarla.
            let ocupada = self.is_mapped(va);
            if ocupada || self.ensure_mapped(va).is_none() {
                crate::klogln!("mremap: {va:#x} no se puede mapear (ya ocupada={ocupada})");
                self.rollback_grow(addr, start, va, old_len, new_len);
                return None;
            }
            va += 4096;
        }
        Some(addr)
    }

    /// Deshace un `grow_anon` a medias: longitud anterior y solo las páginas
    /// de `[start, hasta)`, que son las que mapeó esta operación.
    fn rollback_grow(&self, addr: u64, start: u64, hasta: u64, old_len: u64, new_len: u64) {
        if hasta > start {
            self.unmap_range(start, hasta - start);
        }
        let mut book = self.inner.mmap.lock();
        if let Some(i) = book
            .regions
            .iter()
            .position(|r| r.virt_start == addr && r.inode == 0 && !r.v12_snapshot && r.len == new_len)
        {
            book.revision = book.revision.checked_add(1).expect("mmap revision exhausted");
            book.regions[i].len = old_len;
        }
    }

    pub fn activate(&self) {
        unsafe { crate::arch::apic::switch_cr3_acknowledge(self.pml4(), Cr3Flags::empty()) };
    }
}

pub fn activate_kernel() {
    unsafe { crate::arch::apic::switch_cr3_acknowledge(mm::kernel_pml4(), Cr3Flags::empty()) };
}

impl AddrSpace {
    /// Eager snapshot of a single-thread Linux address space. Never copy
    /// shared-memory frames, native lazy files, huge pages or device maps.
    pub(crate) fn fork_linux_private(&self)->Option<Self>{
        if !self.is_linux_abi() || self.has_elf_tls() ||
            self.inner.inodo_elf.load(Ordering::Acquire)!=0 || self.paginas()>16384 {return None}
        let (regions,next)=self.with_mmap_mut(|b|{
            let mut regions=Vec::new();
            regions.try_reserve_exact(b.regions.len()).ok()?;
            regions.extend_from_slice(&b.regions);
            Some((regions,b.next))
        })?;
        if regions.iter().any(|r|r.inode!=0 || r.shm_id!=0 || r.v12_snapshot){return None}
        let child=Self::new()?;
        // Parent table traversal and physical reads must exclude reclaim.
        let parent_tables = self.inner.page_tables.lock();
        let root=table_mut(self.pml4());
        let e=&root[0];
        if !e.is_unused(){
            let l3=table_mut(PhysFrame::containing_address(e.addr()));
            for (i3,e3) in l3.iter().enumerate().filter(|(_,e)|!e.is_unused()){
                if e3.flags().contains(PageTableFlags::HUGE_PAGE){return None}
                let l2=table_mut(PhysFrame::containing_address(e3.addr()));
                for (i2,e2) in l2.iter().enumerate().filter(|(_,e)|!e.is_unused()){
                    if e2.flags().contains(PageTableFlags::HUGE_PAGE){return None}
                    let l1=table_mut(PhysFrame::containing_address(e2.addr()));
                    for (i1,e1) in l1.iter().enumerate().filter(|(_,e)|!e.is_unused()){
                        let flags=e1.flags();
                        if !flags.contains(PageTableFlags::PRESENT|PageTableFlags::USER_ACCESSIBLE){return None}
                        let va=((i3 as u64)<<30)|((i2 as u64)<<21)|((i1 as u64)<<12);
                        let prot=match (flags.contains(PageTableFlags::WRITABLE),flags.contains(PageTableFlags::NO_EXECUTE)){
                            (true,true)=>UserProt::Rw,
                            (false,true)=>UserProt::R,
                            (false,false)=>UserProt::Rx,
                            (true,false)=>return None,
                        };
                        child.ensure_mapped_prot(va,prot)?;
                        let bytes=unsafe{core::slice::from_raw_parts(mm::phys_to_virt(e1.addr().as_u64()).as_ptr::<u8>(),4096)};
                        child.write(va,bytes)?;
                    }
                }
            }
        }
        drop(parent_tables);
        child.with_mmap_mut(|b|{b.regions=regions;b.next=next;});
        // Copia propia: a partir de aquí cada proceso mueve la suya.
        let brk=*self.inner.brk.lock();
        *child.inner.brk.lock()=brk;
        child.set_linux_abi();
        Some(child)
    }
}
