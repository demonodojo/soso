//! Reclaim de páginas mmap RO file-backed bajo presión de memoria.
//!
//! Las páginas se registran al resolver un page fault; si `free_frames` cae
//! bajo la marca de agua, se desmapean las más antiguas **sin** borrar la
//! `MmapRegion`, de modo que un acceso posterior vuelve a faultar y recarga
//! desde sosomfs.
//!
//! Algoritmo **clock** (segunda oportunidad): un re-acceso reciente (touch
//! vía `register` de la misma VA) pone el bit; al evictar se salta una vez.
//! El TLB shootdown se agrupa por lote para no saturar el IPI en cada página.

use alloc::collections::VecDeque;
use core::sync::atomic::{AtomicUsize, Ordering};
use crate::task::addrspace::{AddrSpace, WeakAddrSpace};
use spin::Mutex;
use x86_64::structures::paging::FrameDeallocator;
#[cfg(feature = "v12-test-model-pressure")]
use x86_64::structures::paging::{FrameAllocator, PhysFrame};

/// Reserva mínima de frames libres (4 MiB).
const WATERMARK_FRAMES: usize = 1024;
/// Páginas a considerar por ronda de clock antes de forzar.
const CLOCK_SCAN: usize = 32;
/// Bound work in a fault path: PROCS may be held and remote TLB
/// acknowledgements may not arrive until after the caller returns.
const MAX_PRESSURE_VICTIMS: usize = 4096;


struct CachedPage {
    /// Débil: ver `WeakAddrSpace`.
    space: WeakAddrSpace,
    /// Monotonic address-space identity; physical PML4 frames can be reused.
    space_id: u64,
    va: u64,
    /// Physical identity at registration; never evict a replacement frame.
    phys: u64,
    /// `true` si el mapeo es de 2 MiB.
    is_2m: bool,
    /// Segunda oportunidad (clock).
    referenced: bool,
    #[cfg(feature = "v12-test-model-reclaim")]
    model: bool,
}

struct ReclaimState {
    queue: VecDeque<CachedPage>,
}

static RECLAIM: Mutex<ReclaimState> = Mutex::new(ReclaimState {
    queue: VecDeque::new(),
});

// Detached frames are not allocatable until every target has flushed.
// A missing acknowledgement deliberately retains the frame.
struct RetiredFrame {
    frame:x86_64::structures::paging::PhysFrame,
    huge:bool,
    ticket:crate::arch::apic::TlbTicket,
}
static RETIRED:Mutex<VecDeque<RetiredFrame>>=Mutex::new(VecDeque::new());

// Physical 4 KiB units, not number of queue entries. Count the batch
// staging slots too, and never subtract a permanently quarantined frame.
static RETIRED_FRAMES:AtomicUsize=AtomicUsize::new(0);
static QUARANTINED_FRAMES:AtomicUsize=AtomicUsize::new(0);

fn frame_units(huge:bool)->usize{if huge{512}else{1}}

/// Diagnostic counters. The first includes queued, staged and permanently
/// quarantined frames. Independent loads are not an atomic joint snapshot.
/// Neither counter grants allocation capacity or substitutes for a TLB ack.
pub(crate) fn retirement_counts()->(usize,usize){
    (RETIRED_FRAMES.load(Ordering::Acquire),QUARANTINED_FRAMES.load(Ordering::Acquire))
}

// Disposable pressure fixture: observe the exact victim's return to the
// allocator, after the retirement ticket has completed on every target CPU.
#[cfg(feature = "v12-test-model-pressure")]
static PRESSURE_WATCH: core::sync::atomic::AtomicU64 =
    core::sync::atomic::AtomicU64::new(0);
#[cfg(feature = "v12-test-model-pressure")]
static PRESSURE_RETURNED: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);

#[cfg(feature = "v12-test-model-pressure")]
pub(crate) fn take_pressure_return_observation() -> bool {
    PRESSURE_RETURNED.swap(false, core::sync::atomic::Ordering::AcqRel)
}

type DetachedFrame = (x86_64::structures::paging::PhysFrame, bool);

fn retire_frames(frames: impl Iterator<Item=DetachedFrame>, count: usize) {
    if count == 0 { return; }
    // The ticket follows *all* detachments. A single broadcast covers
    // the whole batch; every frame still waits for every target's ack.
    if let Some(ticket) = crate::arch::apic::request_tlb_retirement() {
        let mut queue = RETIRED.lock();
        if queue.try_reserve(count).is_ok() {
            for (frame, huge) in frames {
                queue.push_back(RetiredFrame { frame, huge, ticket });
            }
            return;
        }
    }
    // A missing ticket or queue capacity deliberately quarantines these
    // frames forever. The physical allocator never gets them back.
    for (_,huge) in frames{
        QUARANTINED_FRAMES.fetch_add(frame_units(huge),Ordering::Release);
    }
}

pub(crate) fn retire_frame(frame:x86_64::structures::paging::PhysFrame,huge:bool){
    RETIRED_FRAMES.fetch_add(frame_units(huge),Ordering::Release);
    retire_frames(core::iter::once((frame, huge)), 1);
}

/// Bounded, allocation-free staging for contiguous unmaps. Drop publishes
/// even a partial batch; never send an acknowledgement request before the
/// last PTE in that batch is detached.
pub(crate) struct RetirementBatch {
    entries: [Option<DetachedFrame>; 32],
    count: usize,
}

impl RetirementBatch {
    pub(crate) fn new() -> Self {
        Self { entries: [None; 32], count: 0 }
    }

    pub(crate) fn push(&mut self, frame: x86_64::structures::paging::PhysFrame, huge: bool) {
        RETIRED_FRAMES.fetch_add(frame_units(huge),Ordering::Release);
        self.entries[self.count] = Some((frame, huge));
        self.count += 1;
        if self.count == self.entries.len() { self.flush(); }
    }

    fn flush(&mut self) {
        let count = self.count;
        self.count = 0;
        retire_frames(self.entries[..count].iter_mut().filter_map(Option::take), count);
        // If ticket/queue allocation failed, these frames remain retired
        // permanently; clear the staging slots without freeing them.
        self.entries[..count].fill(None);
    }
}

impl Drop for RetirementBatch {
    fn drop(&mut self) { self.flush(); }
}

pub(crate) fn drain_retired(){
    // Scheduler may call this frequently. Bound each pass and never wait
    // for a remote CPU or a competing drainer.
    let Some(allocator) = crate::mm::FRAME_ALLOC.get() else { return; };
    let Some(mut queue)=RETIRED.try_lock() else{return;};
    // Never block on the allocator while holding the retirement queue.
    let Some(mut alloc) = allocator.try_lock() else { return; };
    // Visit each entry at most once per pass, even when every ticket is pending.
    let budget = queue.len().min(1024);
    for _ in 0..budget {
        let Some(entry) = queue.pop_front() else { break; };
        if !entry.ticket.complete() {
            // Rotate pending tickets so a stalled CPU cannot hide later completed ones.
            queue.push_back(entry);
            continue;
        }
        let units=frame_units(entry.huge);
        if !alloc.reserve_retired_return(units){
            // Even an acknowledged frame is still owned by this queue
            // until the allocator can actually accept the whole return.
            queue.push_back(entry);
            continue;
        }
        unsafe{
            if entry.huge{alloc.deallocate_2m(entry.frame);}
            else{alloc.deallocate_frame(entry.frame);}
        }
        RETIRED_FRAMES.fetch_sub(units,Ordering::Release);
        #[cfg(feature = "v12-test-model-pressure")]
        if !entry.huge && PRESSURE_WATCH.compare_exchange(
            entry.frame.start_address().as_u64(), 0,
            core::sync::atomic::Ordering::AcqRel,
            core::sync::atomic::Ordering::Acquire,
        ).is_ok() {
            PRESSURE_RETURNED.store(true, core::sync::atomic::Ordering::Release);
        }
    }
}

/// Frames registrados como evictables (4 KiB cada entrada; 2 MiB cuenta 512).
pub fn reclaimable_frames() -> usize {
    RECLAIM
        .lock()
        .queue
        .iter()
        .filter(|e| e.space.vivo())
        .map(|e| if e.is_2m { 512 } else { 1 })
        .sum()
}

/// Registra una página file-backed RO recién mapeada. **O(1)**.
///
/// AVERÍA (2026-08-02): esto recorría la cola ENTERA en cada fallo de página
/// para deduplicar, y la cola no se purgaba ni al `munmap` ni al morir el
/// proceso. Con `soso-llm` haciendo streaming —mapea shards, los usa, los
/// desmapea y vuelve a mapearlos en el token siguiente— la cola se llenaba de
/// entradas muertas y cada fallo costaba más que el anterior: coste cuadrático
/// en el número de páginas. Con el modelo `tiny` (2,3 MiB) ya eran ~4600
/// entradas y ~10 M comparaciones por token; con un modelo de 512 MiB serían
/// 131 072 páginas y no se acaba nunca.
///
/// El escaneo estaba para no meter duplicados. Se puede quitar porque la fuente
/// de los duplicados ya no existe: `handle_mmap_fault` sale antes si la página
/// está mapeada, así que un fallo significa que NO lo está, y las entradas
/// obsoletas se dan de baja en `forget_range` (munmap) y `forget_space` (muerte
/// del proceso). Sin esas dos bajas el escaneo sólo tapaba la fuga.
pub fn register(space: &AddrSpace, va: u64, is_2m: bool) {
    register_impl(space, va, is_2m, false);
}

#[cfg(feature = "v12-test-model-reclaim")]
pub(crate) fn register_model(space: &AddrSpace, va: u64) {
    register_impl(space, va, false, true);
}

fn register_impl(space: &AddrSpace, va: u64, is_2m: bool, _model: bool) {
    let va = if is_2m {
        va & !(2 * 1024 * 1024 - 1)
    } else {
        va & !0xfff
    };
    let mut st = RECLAIM.lock();
    let Some(phys) = space.reclaim_identity(va, is_2m) else { return; };
    // Under memory pressure, failure to track a page leaves it resident.
    if st.queue.try_reserve(1).is_err() { return; }
    st.queue.push_back(CachedPage {
        space: space.downgrade(),
        space_id: space.id(),
        va,
        phys,
        is_2m,
        referenced: true,
        #[cfg(feature = "v12-test-model-reclaim")]
        model: _model,
    });
}

/// Da de baja las páginas de `[start, start+len)` de este espacio.
///
/// La llama `munmap`: sin esto, desmapear un shard dejaba sus páginas en la cola
/// apuntando a VAs que ya no existen —y peor, esa VA puede reutilizarse para otra
/// región (el asignador de mmap es first-fit), con lo que un desalojo posterior
/// tiraría la página de OTRA cosa.
pub fn forget_range(space: &AddrSpace, start: u64, len: u64) {
    if len == 0 {
        return;
    }
    let fin = start.saturating_add(len);
    let space_id = space.id();
    let mut st = RECLAIM.lock();
    st.queue
        .retain(|e| !(e.space_id == space_id && e.va < fin && e.va.saturating_add(if e.is_2m {2*1024*1024}else{4096}) > start));
}

/// Da de baja todo lo de un espacio que se muere.
///
/// Cada entrada guarda un `AddrSpace`, que es un `Arc`: mientras la cola tenga
/// una, el espacio del proceso muerto NO se libera y sus tablas de páginas siguen
/// ocupando memoria. Un proceso por token de `soso-llm` y la cuenta sale sola.
pub fn forget_space(space: &AddrSpace) {
    let space_id = space.id();
    let mut st = RECLAIM.lock();
    st.queue.retain(|e| e.space_id != space_id);
}

/// Ventanas intocables mientras un dispositivo lee de ellas por DMA.
///
/// Hace falta porque las páginas mmap RO de pesos son justo las evictables: otro
/// core que faltee puede desmapearlas y devolver sus frames al asignador **en
/// medio** de la copia, y con un DMA leyendo directamente de ellas eso no es un
/// fallo de página, es leer lo que ya haya escrito otro. Es una lista, no un bit
/// por entrada: la cola llega a cientos de miles de páginas y recorrerla en cada
/// subida sería O(n); ventanas hay una por subida en vuelo.
// A DMA pin owns a strong reference: exec/exit may remove the process,
// but cannot destroy its page tables or release its frames mid-transfer.
struct DmaPin {
    space: AddrSpace,
    start: u64,
    end: u64,
}
static PINCHADAS: Mutex<alloc::vec::Vec<DmaPin>> = Mutex::new(alloc::vec::Vec::new());

// Serialize explicit mapping mutations with admission of new DMA pins.
// Lock order: mutation gate -> RECLAIM -> PINCHADAS.
static PIN_MUTATION: Mutex<()> = Mutex::new(());

pub(crate) fn guard_unpinned_range(space: &AddrSpace, start: u64, len: u64)
    -> Option<spin::MutexGuard<'static, ()>>
{
    let guard = PIN_MUTATION.lock();
    let end = start.checked_add(len)?;
    if PINCHADAS.lock().iter().any(|pin|
        pin.space.id() == space.id() && overlaps(start, end, pin.start, pin.end))
    {
        return None;
    }
    Some(guard)
}

/// Fija `[va, va+len)` de este espacio hasta el `unpin`. Reentrante: dos subidas
/// solapadas añaden dos ventanas y cada `unpin` quita la suya.
#[cfg_attr(not(feature = "lxdde"), allow(dead_code))]
pub fn pin_range(space: &AddrSpace, va: u64, len: u64) -> Option<()> {
    let end = va.checked_add(len)?;
    if va == 0 || len == 0 || end > crate::task::addrspace::USER_MAX {
        return None;
    }
    // Match victim selection's RECLAIM -> PINCHADAS lock order. Once
    // this returns, no previously selected victim can still detach a PTE
    // in the newly pinned range. Callers must translate AFTER pinning.
    let _mutation = PIN_MUTATION.lock();
    let _selection = RECLAIM.lock();
    let mut pins = PINCHADAS.lock();
    pins.try_reserve(1).ok()?;
    pins.push(DmaPin { space: space.clone(), start: va, end });
    Some(())
}

#[cfg_attr(not(feature = "lxdde"), allow(dead_code))]
pub fn unpin_range(space: &AddrSpace, va: u64, len: u64) {
    let removed = {
        let mut st = PINCHADAS.lock();
        let i = st.iter().position(|pin| pin.space.id() == space.id()
            && pin.start == va && pin.end == va.saturating_add(len));
        i.map(|i| st.swap_remove(i))
    };
    // Never run address-space destruction with the pin-list lock held.
    drop(removed);
}

/// Scope-bound pin for synchronous DMA. Construct before translating user
/// pages and keep alive until the device has stopped accessing them.
#[cfg(any(feature = "lxdde", feature = "v12-test-model-reclaim"))]
pub(crate) struct DmaPinGuard<'a> {
    space: &'a AddrSpace,
    start: u64,
    len: u64,
}

#[cfg(any(feature = "lxdde", feature = "v12-test-model-reclaim"))]
impl<'a> DmaPinGuard<'a> {
    pub(crate) fn new(space: &'a AddrSpace, start: u64, len: u64) -> Option<Self> {
        if len == 0 || start.checked_add(len)? > crate::task::addrspace::USER_MAX {
            return None;
        }
        pin_range(space, start, len)?;
        Some(Self { space, start, len })
    }
}

#[cfg(any(feature = "lxdde", feature = "v12-test-model-reclaim"))]
impl Drop for DmaPinGuard<'_> {
    fn drop(&mut self) {
        unpin_range(self.space, self.start, self.len);
    }
}

/// `true` si esta página cae en alguna ventana fijada. Con la lista vacía —el
/// caso normal— es una comparación y fuera.
// Half-open intervals: touching endpoints, empty intervals and other
// address spaces never block reclaim or an explicit mapping mutation.
fn overlaps(start: u64, end: u64, other_start: u64, other_end: u64) -> bool {
    start < end && other_start < other_end && start < other_end && other_start < end
}

#[cfg(test)]
mod tests {
    use super::overlaps;

    #[test]
    fn pin_overlap_is_half_open_and_handles_empty_ranges() {
        assert!(overlaps(4096, 8192, 8191, 12288));
        assert!(overlaps(4096, 8192, 4096, 8192));
        assert!(!overlaps(4096, 8192, 8192, 12288));
        assert!(!overlaps(4096, 8192, 0, 4096));
        assert!(!overlaps(4096, 8192, 5000, 5000));
        assert!(!overlaps(5000, 5000, 4096, 8192));
    }
}

fn pinchada(e: &CachedPage) -> bool {
    let st = PINCHADAS.lock();
    if st.is_empty() {
        return false;
    }
    let fin = e.va.saturating_add(if e.is_2m { 2 * 1024 * 1024 } else { 4096 });
    st.iter()
        .any(|pin| pin.space.id() == e.space_id && overlaps(e.va, fin, pin.start, pin.end))
}

/// Saca de la cola la primera candidata que no esté fijada, rotando las que sí.
fn primera_no_pinchada(st: &mut ReclaimState) -> Option<CachedPage> {
    for _ in 0..st.queue.len() {
        let e = st.queue.pop_front()?;
        if pinchada(&e) {
            st.queue.push_back(e);
        } else {
            return Some(e);
        }
    }
    None
}

/// Libera frames hasta que haya al menos `watermark + need` libres.
pub fn ensure_free_frames(need: usize) -> bool {
    let target = WATERMARK_FRAMES.saturating_add(need);
    drain_retired();
    for _ in 0..MAX_PRESSURE_VICTIMS {
        let free = crate::mm::FRAME_ALLOC
            .get()
            .map(|a| a.lock().free_frames())
            .unwrap_or(0);
        if free >= target {
            return true;
        }
        {
            let mut st = RECLAIM.lock();
            if st.queue.is_empty() {
                return free >= need;
            }
            let mut victim = None;
            let budget = CLOCK_SCAN.min(st.queue.len());
            for _ in 0..budget {
                let Some(mut e) = st.queue.pop_front() else { break; };
                if pinchada(&e) {
                    e.referenced = true;
                    st.queue.push_back(e);
                } else if e.referenced {
                    e.referenced = false;
                    st.queue.push_back(e);
                } else {
                    victim = Some(e);
                    break;
                }
            }
            let Some(e) = victim.or_else(|| primera_no_pinchada(&mut st))
                else { return free >= need; };
            // No temporary Vec allocations while reclaiming memory.
            let held = e.space.upgrade();
            #[cfg(feature = "v12-test-model-reclaim")]
            let mut model_detached = false;
            if let Some(sp) = held.as_ref() {
                let _detached = sp.evict_page_if_identity(e.va, e.is_2m, e.phys);
                #[cfg(feature = "v12-test-model-reclaim")]
                {
                    model_detached = e.model && _detached;
                }
            }
            drop(st);
            drop(held);
            #[cfg(feature = "v12-test-model-reclaim")]
            if model_detached {
                use core::sync::atomic::{AtomicU64, Ordering};
                static MODEL_PRESSURE_EVICTIONS: AtomicU64 = AtomicU64::new(0);
                let n = MODEL_PRESSURE_EVICTIONS.fetch_add(1, Ordering::Relaxed) + 1;
                if n % 4096 == 0 {
                    crate::println!("V12_MODEL_STREAM_PRESSURE_EVICTIONS={n}");
                }
            }
        }
        drain_retired();
    }
    // Pending retirement is not free memory. Never spin waiting for it.
    drain_retired();
    crate::mm::FRAME_ALLOC.get().is_some_and(|a| a.lock().free_frames() >= need)
}

/// Deterministic eviction for the disposable v12 model fixture only.
/// The caller holds PROCS and has verified the protected backing region.
/// Use exactly the same queue identity, DMA exclusion and retirement
/// path as pressure-driven eviction, without exhausting guest RAM.
#[cfg(feature = "v12-test-model-reclaim")]
pub(crate) fn evict_model_test_page(space: &AddrSpace, va: u64) -> bool {
    let mut st = RECLAIM.lock();
    let Some(i) = st.queue.iter().position(|e|
        e.space_id == space.id() && e.va == va && !e.is_2m && !pinchada(e))
    else { return false; };
    let Some(e) = st.queue.remove(i) else { return false; };
    // This address space is strongly held by the caller.
    if !space.is_mapped(va) { return false; }
    space.evict_page_if_identity(e.va, false, e.phys)
}

/// Exercise both DMA exclusion and the explicit mutation gate without a
/// physical GPU. The caller serializes model faults and mapping mutations
/// with PROCS. Release the synthetic pin on every return path.
#[cfg(feature = "v12-test-model-reclaim")]
pub(crate) fn test_model_pin_exclusion(space: &AddrSpace, va: u64) -> bool {
    let Some(phys) = space.reclaim_identity(va, false) else { return false; };
    if pin_range(space, va, 4096).is_none() { return false; }
    let rejected = !evict_model_test_page(space, va);
    let unchanged = space.reclaim_identity(va, false) == Some(phys);
    let mutation_rejected = guard_unpinned_range(space, va, 4096).is_none();
    unpin_range(space, va, 4096);
    let released = guard_unpinned_range(space, va, 4096).is_some();
    rejected && unchanged && mutation_rejected && released
}

/// Real allocator pressure in a disposable guest. Hold unexposed physical
/// frames temporarily; leave a safety reserve for interrupts and I/O.
/// Exercise ordinary pressure-driven victim selection, not the forced
/// single-page helper. All held frames are returned even on test failure.
#[cfg(feature = "v12-test-model-pressure")]
pub(crate) fn test_model_physical_pressure(space: &AddrSpace, victim: u64, keep: u64) -> bool {
    const REMAIN: usize = WATERMARK_FRAMES - 32;
    const MAX_HELD: usize = 512 * 1024; // at most 2 GiB
    if victim == keep { return false; }
    let Some(victim_phys) = space.reclaim_identity(victim, false) else { return false; };
    let Some(_pin) = DmaPinGuard::new(space, keep, 4096) else { return false; };
    let Some(keep_phys) = space.reclaim_identity(keep, false) else { return false; };
    let Some(allocator) = crate::mm::FRAME_ALLOC.get() else { return false; };
    // Do not mistake already-completed retirement from the earlier fixture
    // for the reclaim of a page under the pressure imposed below.
    drain_retired();
    let before = allocator.lock().free_frames();
    let count = before.saturating_sub(REMAIN);
    if count == 0 || count > MAX_HELD { return false; }
    let mut held: alloc::vec::Vec<PhysFrame> = alloc::vec::Vec::new();
    if held.try_reserve_exact(count).is_err() { return false; }
    {
        let mut alloc = allocator.lock();
        if !alloc.reserve_pressure_return_slots(count) { return false; }
        for _ in 0..count {
            // Other CPUs may have allocated since the initial snapshot.
            if alloc.free_frames() <= REMAIN { break; }
            let Some(frame) = alloc.allocate_frame() else { break; };
            held.push(frame);
        }
    }
    let actual_held = held.len();
    let low = allocator.lock().free_frames();
    if actual_held != 0 && low < WATERMARK_FRAMES {
        PRESSURE_WATCH.store(victim_phys, core::sync::atomic::Ordering::Release);
    }
    let result = actual_held != 0 && low < WATERMARK_FRAMES
        && ensure_free_frames(1)
        && !space.is_mapped(victim)
        && space.reclaim_identity(keep, false) == Some(keep_phys);
    {
        let mut alloc = allocator.lock();
        for frame in held.drain(..) {
            // No held frame was ever published in a PTE or to a device.
            unsafe { alloc.deallocate_frame(frame); }
        }
    }
    if result {
        crate::println!("V12_MODEL_TEST_PHYSICAL_PRESSURE_OK held={} low={}", actual_held, low);
    }
    result
}

/// Evicta un lote explícito. Lo usa `drivers::dma::alloc_pages` cuando se queda
/// sin memoria contigua, que es el caso para el que se escribió.
pub fn evict_batch(max_pages: usize) {
    for _ in 0..max_pages {
        let mut st = RECLAIM.lock();
        let Some(e) = primera_no_pinchada(&mut st) else { break; };
        let held = e.space.upgrade();
        if let Some(sp) = held.as_ref() {
            sp.evict_page_if_identity(e.va, e.is_2m, e.phys);
        }
        // Drop the strong reference only outside the queue lock.
        drop(st);
        drop(held);
    }
    drain_retired();
}
