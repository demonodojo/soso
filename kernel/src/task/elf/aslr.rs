//! Randomized native ELF placement. No deterministic fallback on entropy failure.
use super::*;

fn random() -> Result<u64, &'static str> {
    // CPUID leaf 1 ECX bit 30: RDRAND.
    if (unsafe { core::arch::x86_64::__cpuid(1) }).ecx & (1 << 30) == 0 {
        return Err("ASLR: RDRAND unavailable");
    }
    for _ in 0..16 {
        let mut v=0;
        if unsafe { core::arch::x86_64::_rdrand64_step(&mut v) } == 1 {return Ok(v)}
    }
    Err("ASLR: entropy unavailable")
}

/// Select an aligned base in [start,end), leaving room for span.
pub(super) fn choose(start:u64,end:u64,span:u64,align:u64) -> Result<u64,&'static str> {
    if !align.is_power_of_two() || span==0 {return Err("ASLR invalid layout")}
    let first=start.checked_next_multiple_of(align).ok_or("ASLR overflow")?;
    let last=end.checked_sub(span).ok_or("ASLR window too small")? & !(align-1);
    if first>last {return Err("ASLR window too small")}
    let count=(last-first)/align+1;
    // Rejection sampling avoids modulo bias, with a bounded retry count.
    let cutoff=u64::MAX-u64::MAX%count;
    for _ in 0..16 {
        let n=random()?;
        if n<cutoff {return Ok(first+(n%count)*align)}
    }
    Err("ASLR sampling failed")
}

pub(super) fn alignment(elf:&ElfFile<'_>) -> Result<u64,&'static str> {
    let mut align=4096;
    for p in elf.program_iter() {
        if p.get_type()?!=Type::Load {continue}
        let a=p.align().max(1);
        if !a.is_power_of_two() {return Err("ASLR invalid ELF alignment")}
        align=align.max(a);
    }
    Ok(align)
}
