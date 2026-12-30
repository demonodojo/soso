//! Segmentos de memoria compartida entre procesos (ids globales).

use alloc::vec::Vec;
use spin::Mutex;
use x86_64::structures::paging::{FrameAllocator, FrameDeallocator, PhysFrame, Size4KiB};

use super::addrspace::{AddrSpace, UserProt};
use super::mmap::{self, MmapRegion};
use crate::mm;

const SHM_MAX_SEGMENTS: usize = 32;

struct Segment {
    id: u64,
    frames: Vec<PhysFrame<Size4KiB>>,
    len: u64,
    creador_as: u64,
    contenedor: u64,
    owner_live: bool,
    concedidos: Vec<u64>,
    refs: u32,
}

fn list_pages<T>(capacity:usize)->u64{
    u64::try_from(capacity.saturating_mul(core::mem::size_of::<T>()).div_ceil(4096))
        .unwrap_or(u64::MAX)
}
impl Segment{
    fn reserved_pages(&self)->u64{
        (self.len/4096)
            .saturating_add(list_pages::<PhysFrame<Size4KiB>>(self.frames.capacity()))
            .saturating_add(list_pages::<u64>(self.concedidos.capacity()))
    }
}

// Allocated under SEGMENTS; never recycle a public handle.
static NEXT_ID: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(1);

static SEGMENTS: Mutex<Vec<Option<Segment>>> = Mutex::new(Vec::new());

fn align_len(len: u64) -> Result<u64, i64> {
    // Limit only by representable mapping geometry; actual memory
    // admission below charges frames plus the persistent frame index.
    let aligned=len.checked_next_multiple_of(4096).ok_or(-soso_abi::EINVAL)?;
    if aligned==0 || aligned>soso_abi::MMAP_LIMIT-soso_abi::MMAP_BASE{
        return Err(-soso_abi::EINVAL);
    }
    Ok(aligned)
}

pub fn create(len: u64, creador_as: u64, contenedor: u64, available: u64) -> Result<u64, i64> {
    let len = align_len(len)?;
    let pages=usize::try_from(len/4096).map_err(|_|-soso_abi::ENOMEM)?;
    if pages>mm::FRAME_ALLOC.get().ok_or(-soso_abi::ENOMEM)?.lock().free_frames(){
        return Err(-soso_abi::ENOMEM);
    }
    let mut segs = SEGMENTS.lock();
    if segs.len() >= SHM_MAX_SEGMENTS && !segs.iter().any(|s| s.is_none()) {
        return Err(-soso_abi::EMFILE);
    }
    // Account for the persistent frame index as well as payload pages.
    // Allocate all fallible metadata before claiming any physical frame.
    let metadata_room=available.checked_sub(pages as u64).ok_or(-soso_abi::ENOMEM)?;
    if list_pages::<PhysFrame<Size4KiB>>(pages)>metadata_room{return Err(-soso_abi::ENOMEM);}
    let mut frames=Vec::new();
    frames.try_reserve_exact(pages).map_err(|_|-soso_abi::ENOMEM)?;
    if list_pages::<PhysFrame<Size4KiB>>(frames.capacity())>metadata_room{return Err(-soso_abi::ENOMEM);}
    if !segs.iter().any(|s|s.is_none()){
        segs.try_reserve(1).map_err(|_|-soso_abi::ENOMEM)?;
    }
    let id = NEXT_ID.fetch_update(core::sync::atomic::Ordering::Relaxed, core::sync::atomic::Ordering::Relaxed, |n| n.checked_add(1)).map_err(|_| -soso_abi::ENOMEM)?;
    let mut fa = mm::FRAME_ALLOC.get().ok_or(-soso_abi::ENOMEM)?.lock();
    // Other cores may have allocated since the earlier cheap check.
    // Pre-admit immediate rollback capacity under this exact lock.
    if pages>fa.free_frames() || !fa.reserve_batch_rollback(pages){return Err(-soso_abi::ENOMEM);}
    for _ in 0..pages {
        let Some(f) = FrameAllocator::<Size4KiB>::allocate_frame(&mut *fa) else {
            for frame in frames.drain(..) {
                unsafe { fa.deallocate_frame(frame); }
            }
            return Err(-soso_abi::ENOMEM);
        };
        frames.push(f);
    }
    drop(fa);
    for f in &frames {
        let va = mm::phys_to_virt(f.start_address().as_u64()).as_u64();
        unsafe {
            core::ptr::write_bytes(va as *mut u8, 0, 4096);
        }
    }
    let seg = Segment {
        id,
        frames,
        len,
        creador_as,
        contenedor,
        owner_live: true,
        concedidos: Vec::new(),
        refs: 1,
    };
    if let Some(hole) = segs.iter().position(|s| s.is_none()) {
        segs[hole] = Some(seg);
        Ok(id)
    } else {
        segs.push(Some(seg));
        Ok(id)
    }
}

fn permitido(seg: &Segment, as_id: u64, contenedor: u64) -> bool {
    seg.owner_live && seg.contenedor == contenedor
        && (seg.creador_as == as_id || seg.concedidos.iter().any(|&a| a == as_id))
}

// Caller holds PROCS across admission and the grant mutation.
pub fn grant(id: u64, caller: u64, target_as: u64, contenedor: u64, available:u64) -> Result<(), i64> {
    if id == 0 { return Err(-soso_abi::EINVAL); }
    let mut segs = SEGMENTS.lock();
    let seg = segs.iter_mut().flatten().find(|s| s.id == id).ok_or(-soso_abi::EINVAL)?;
    if !seg.owner_live || seg.contenedor != contenedor || seg.creador_as != caller {
        return Err(-soso_abi::EPERM);
    }
    if !seg.concedidos.iter().any(|&a| a == target_as) {
        if seg.concedidos.len()==seg.concedidos.capacity(){
            // The old allocation stays live during replacement. Admit
            // the entire temporary copy, not just its net growth.
            let count=seg.concedidos.len().checked_add(1).ok_or(-soso_abi::ENOMEM)?;
            if list_pages::<u64>(count)>available{return Err(-soso_abi::ENOMEM);}
            let mut next=Vec::new();
            next.try_reserve_exact(count).map_err(|_|-soso_abi::ENOMEM)?;
            if list_pages::<u64>(next.capacity())>available{return Err(-soso_abi::ENOMEM);}
            next.extend_from_slice(&seg.concedidos);
            seg.concedidos=next;
        }
        seg.concedidos.push(target_as);
    }
    Ok(())
}

pub fn map(id: u64, space: AddrSpace, contenedor: u64, available: u64) -> Result<u64, i64> {
    if id == 0 {
        return Err(-soso_abi::EINVAL);
    }
    let as_id = space.id();
    let mut segs = SEGMENTS.lock();
    let Some(seg) = segs.iter_mut().flatten().find(|s| s.id == id) else {
        return Err(-soso_abi::EINVAL);
    };
    if !permitido(seg, as_id, contenedor) {
        return Err(-soso_abi::EPERM);
    }
    if seg.len / 4096 > available { return Err(-soso_abi::ENOMEM); }
    // The temporary index is required while SEGMENTS is unlocked.
    // Reserve it fallibly before incrementing the mapping reference.
    let room=available.checked_sub(seg.len/4096).ok_or(-soso_abi::ENOMEM)?;
    if list_pages::<PhysFrame<Size4KiB>>(seg.frames.len())>room{return Err(-soso_abi::ENOMEM);}
    let mut frames=Vec::new();
    frames.try_reserve_exact(seg.frames.len()).map_err(|_|-soso_abi::ENOMEM)?;
    if list_pages::<PhysFrame<Size4KiB>>(frames.capacity())>room{return Err(-soso_abi::ENOMEM);}
    frames.extend_from_slice(&seg.frames);
    seg.refs = seg.refs.checked_add(1).ok_or(-soso_abi::ENOMEM)?;
    let len = seg.len;
    drop(segs);

    let virt_result = space.with_mmap_mut(|book| {
        let virt = mmap::next_addr(&book.regions, 0, len).ok_or(-soso_abi::ENOMEM)?;
        let tables=space.range_table_pages(virt,len).ok_or(-soso_abi::ENOMEM)?;
        let room=room.checked_sub(list_pages::<PhysFrame<Size4KiB>>(frames.capacity()))
            .and_then(|n|n.checked_sub(tables)).ok_or(-soso_abi::ENOMEM)?;
        // A stale PTE must not be replaced or free someone else's frame.
        if (virt..virt+len).step_by(4096).any(|va|space.is_mapped(va)){
            return Err(-soso_abi::EINVAL);
        }
        book.reserve_region(room)?;
        book.regions.push(MmapRegion {
            virt_start: virt,
            len,
            inode: 0,
            file_offset: 0,
            file_len: 0,
            writable: true,
            exec: false,
            sin_acceso: false,
            shm_id: id,
            v12_snapshot: false,
        });
        Ok::<u64, i64>(virt)
    });
    let virt = match virt_result {
        Ok(v) => v,
        Err(e) => { drop_ref(id); return Err(e); }
    };

    let mut off = 0u64;
    for f in frames {
        if space
            .map_page(virt + off, f, UserProt::Rw)
            .is_none()
        {
            space.unmap_range_keep_frames(virt, off);
            space.with_mmap_mut(|book| book.regions.retain(|r| r.virt_start != virt));
            drop_ref(id);
            return Err(-soso_abi::ENOMEM);
        }
        off += 4096;
    }
    Ok(virt)
}

pub fn drop_ref(id: u64) {
    if id == 0 {
        return;
    }
    let mut segs = SEGMENTS.lock();
    let Some(entry) = segs.iter_mut().find(|entry| entry.as_ref().is_some_and(|s| s.id == id)) else {
        return;
    };
    let Some(seg) = entry.as_mut() else {
        return;
    };
    seg.refs = seg.refs.saturating_sub(1);
    if seg.refs == 0 {
        let Some(mut seg) = entry.take() else {
            return;
        };
        free_frames(&mut seg.frames);
    }
}

fn free_frames(frames: &mut Vec<PhysFrame<Size4KiB>>) {
    // All mapping references are gone, but a remote CPU can still have
    // a translation from an earlier detach. Issue retirement AFTER the
    // last reference, covering every earlier unmap as well. Never wait
    // for a remote acknowledgement while SEGMENTS or PROCS is held.
    // The unpublished create rollback above can still return directly.
    let mut batch=mm::reclaim::RetirementBatch::new();
    for frame in frames.drain(..){
        batch.push(frame,false);
    }
}

pub fn free(id: u64, as_id: u64, contenedor: u64) -> Result<(), i64> {
    if id == 0 {
        return Err(-soso_abi::EINVAL);
    }
    let mut segs = SEGMENTS.lock();
    let Some(entry) = segs.iter_mut().find(|entry| entry.as_ref().is_some_and(|s| s.id == id)) else {
        return Err(-soso_abi::EINVAL);
    };
    let Some(seg) = entry.as_mut() else {
        return Err(-soso_abi::EINVAL);
    };
    if !seg.owner_live || seg.creador_as != as_id || seg.contenedor != contenedor {
        return Err(-soso_abi::EPERM);
    }
    seg.owner_live = false;
    // No new mapping can be authorized after the creator releases
    // ownership; existing mappings retain their independent refs.
    seg.concedidos=Vec::new();
    seg.refs = seg.refs.saturating_sub(1);
    if seg.refs == 0 {
        let Some(mut seg) = entry.take() else {
            return Ok(());
        };
        free_frames(&mut seg.frames);
    }
    Ok(())
}

/// Drop the creator reference exactly once when its last address-space owner
/// exits. Existing mappings retain their independent references.
pub fn owner_gone(as_id: u64) {
    let mut segs = SEGMENTS.lock();
    for entry in segs.iter_mut() {
        let Some(seg) = entry.as_mut() else { continue; };
        // Remove a dead grantee even if it did not create this
        // segment. Handles are monotonic: never transfer stale grants
        // to an unrelated future address space.
        seg.concedidos.retain(|&id|id!=as_id);
        if seg.concedidos.is_empty(){seg.concedidos=Vec::new();}
        if seg.creador_as != as_id || !seg.owner_live { continue; }
        seg.owner_live = false;
        seg.concedidos=Vec::new();
        seg.refs = seg.refs.saturating_sub(1);
        if seg.refs == 0 {
            if let Some(mut dead) = entry.take() { free_frames(&mut dead.frames); }
        }
    }
}

/// Test-only observation. A segment with outstanding mappings counts
/// as live even if the creator reference has already been released.
#[cfg(feature="v12-test-desktop-apps")]
pub(super) fn probe_has_creator(as_id: u64) -> bool {
    SEGMENTS.lock().iter().flatten().any(|s| s.creador_as == as_id)
}

pub fn reserved_pages(contenedor: u64) -> u64 {
    SEGMENTS.lock().iter().flatten().filter(|s| s.contenedor == contenedor)
        .fold(0u64, |sum, s| sum.saturating_add(s.reserved_pages()))
}

pub(super) fn try_reserved_pages(contenedor:u64)->Option<u64>{
    let segs=SEGMENTS.try_lock()?;
    Some(segs.iter().flatten().filter(|s|s.contenedor==contenedor)
        .fold(0u64,|sum,s|sum.saturating_add(s.reserved_pages())))
}


#[cfg(test)]
mod tests{
    use super::*;
    #[test]
    fn shm_length_uses_mapping_geometry_not_old_byte_ceiling(){
        assert_eq!(align_len(64*1024*1024+1),Ok(64*1024*1024+4096));
        assert!(align_len(0).is_err());
        assert!(align_len(u64::MAX).is_err());
        assert!(align_len(soso_abi::MMAP_LIMIT-soso_abi::MMAP_BASE+1).is_err());
    }
}
