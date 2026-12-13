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

pub struct Layout {
    pub modules: Vec<Option<Module>>,
    span: u64,
    next: u64,
    first: Option<u64>,
}

impl Layout {
    pub fn new() -> Self {
        Self { modules: Vec::new(), span: 0, next: BASE, first: None }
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
            let image = file_slice(data,p.offset(),p.file_size())?.to_vec();
            let span = self.span.checked_add(size).and_then(|v|v.checked_next_multiple_of(align))
                .ok_or("TLS overflow")?;
            if span>MAX_TLS { return Err("TLS too large"); }
            self.span=span;
            module=Some(Module {offset: -(span as i64),size,image});
        }
        self.modules.push(module);
        Ok(())
    }

    pub fn present(&self) -> bool { self.modules.iter().any(Option::is_some) }

    pub fn allocate(&mut self, space: &AddrSpace) -> Option<u64> {
        let span=self.span.next_multiple_of(4096);
        let len=span.checked_add(TCB)?.next_multiple_of(4096);
        let start=if self.first.is_none() {
            super::aslr::choose(BASE,BASE+0x100_0000,len,4096).ok()?
        } else {self.next};
        let end=start.checked_add(len)?;
        if end>END {return None}
        let tp=start+span;
        for va in (start..end).step_by(4096) {
            if space.is_mapped(va) {return None}
        }
        for va in (start..end).step_by(4096) {
            if space.ensure_mapped(va).is_none() {
                space.unmap_range(start,va-start);
                return None;
            }
        }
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
        if self.first.is_none() { self.first=Some(start); }
        self.next=end;
        result
    }
}
