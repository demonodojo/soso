//! Bounded audit of Talc 4.x free-list metadata. No logging, allocation,
//! or unrelated locks while Talc is held. Inspect the claimed heap's known
//! metadata address rather than reading padding of a repr(Rust) object.

use super::heap::{HEAP_START, TALC_BINS};

const BIN_COUNT: usize = 128;
const MAX_STEPS: usize = 4096;
const NODE_BYTES: u64 = 16;
const BINS_TABLE_BYTES: u64 = BIN_COUNT as u64 * 8;

#[derive(Clone, Copy, Debug)]
enum AuditIssue {
    InvalidTable,
    InvalidNode { bin: usize, node: u64 },
    InvalidNext { bin: usize, node: u64, next: u64 },
    Cycle { bin: usize, node: u64 },
}

fn node_valid(ptr: u64, fin: u64) -> bool {
    ptr % 8 == 0
        && ptr >= TALC_BINS + BINS_TABLE_BYTES
        && ptr.checked_add(NODE_BYTES).is_some_and(|end| end <= fin)
}

// Only dereference a complete aligned free-list node in the mapped heap.
fn next_checked(bin: usize, ptr: u64, fin: u64) -> Result<u64, AuditIssue> {
    if ptr == 0 { return Ok(0); }
    if !node_valid(ptr, fin) {
        return Err(AuditIssue::InvalidNode { bin, node: ptr });
    }
    let next = unsafe { core::ptr::read_volatile(ptr as *const u64) };
    if next != 0 && !node_valid(next, fin) {
        return Err(AuditIssue::InvalidNext { bin, node: ptr, next });
    }
    Ok(next)
}

/// Returns false if the traversal budget was exhausted. A long valid
/// list is not corruption. A detected cycle or invalid node is an error.
fn audit_locked(fin: u64) -> Result<bool, AuditIssue> {
    if TALC_BINS % 8 != 0 || TALC_BINS < HEAP_START
        || TALC_BINS.checked_add(BINS_TABLE_BYTES).is_none_or(|end| end > fin)
    {
        return Err(AuditIssue::InvalidTable);
    }
    let mut complete = true;
    for bin in 0..BIN_COUNT {
        let head = unsafe { core::ptr::read_volatile((TALC_BINS + bin as u64 * 8) as *const u64) };
        let mut slow = head;
        let mut fast = head;
        let mut steps = 0;
        while slow != 0 && steps < MAX_STEPS {
            slow = next_checked(bin, slow, fin)?;
            fast = next_checked(bin, fast, fin)?;
            fast = next_checked(bin, fast, fin)?;
            if slow != 0 && slow == fast {
                return Err(AuditIssue::Cycle { bin, node: slow });
            }
            steps += 1;
        }
        if slow != 0 { complete = false; }
    }
    Ok(complete)
}

pub fn vigilar_huecos(contexto: &str) {
    let bytes = super::heap::heap_mapeado_bytes();
    if bytes == 0 { return; }
    let Some(fin) = HEAP_START.checked_add(bytes) else { return; };
    let Some(result) = super::heap::with_talc_audit(|_| audit_locked(fin)) else {
        return; // A busy allocator must never block this opportunistic audit.
    };
    // Talc is unlocked here, even on corruption. Do not query DMA or
    // print allocator history inside the critical section.
    match result {
        Ok(_) => {}
        Err(issue) => {
            crate::println!("heap: audit failed ({contexto}): {issue:?}");
            super::heap::imprimir_ultimos_accesos();
            panic!("heap: free-list audit failed ({contexto})");
        }
    }
}
