//! L1: explicitly marked ELFOSABI_LINUX static ET_EXEC images.
use super::*;
use alloc::{string::String,vec::Vec};
use crate::task::{Context,addrspace::{STACK_TOP,STACK_SIZE}};

pub fn marked(data:&[u8])->bool {
    data.starts_with(b"\x7fELF\x02\x01") && data.get(7)==Some(&3)
}

pub fn spawn(space:&AddrSpace,data:&[u8],argv:&[String],env:&str)
    ->Result<(Context,u64,u64), &'static str> {
    if !marked(data) {return Err("Linux ABI marker absent")}
    let elf=ElfFile::new(data)?;
    if check_exec(&elf)?!=0 {return Err("Linux L1 requires static ET_EXEC")}
    let h=&elf.header.pt2;
    let phsize=u64::from(h.ph_count())*56;
    let phoff=h.ph_offset();
    let mut phdr=None;
    for p in elf.program_iter() {
        let ty=p.get_type()?;
        if matches!(ty,Type::Tls|Type::Dynamic|Type::Interp) {return Err("Linux L1 TLS/dynamic unsupported")}
        if ty==Type::Load && phoff>=p.offset() &&
            phoff.checked_add(phsize).is_some_and(|end|p.offset().checked_add(p.file_size()).is_some_and(|limit|end<=limit)) {
            phdr=p.virtual_addr().checked_add(phoff-p.offset());
        }
    }
    let phdr=phdr.ok_or("Linux program headers not mapped")?;
    let (entry,brk,_)=load(space,data)?;
    for va in (STACK_TOP-STACK_SIZE..STACK_TOP).step_by(4096) {
        space.ensure_mapped(va).ok_or("Linux stack allocation")?;
    }
    let mut cursor=STACK_TOP;
    let mut push=|bytes:&[u8]|->Result<u64,&'static str>{
        cursor=cursor.checked_sub(bytes.len() as u64).ok_or("Linux stack overflow")?;
        if cursor<STACK_TOP-STACK_SIZE {return Err("Linux stack overflow")}
        space.write(cursor,bytes).ok_or("Linux stack write")?;
        Ok(cursor)
    };
    let mut args=Vec::new();
    for arg in argv {
        if arg.as_bytes().contains(&0) {return Err("NUL in argv")}
        let mut bytes=arg.as_bytes().to_vec();bytes.push(0);
        args.push(push(&bytes)?);
    }
    let mut vars=Vec::new();
    for var in env.lines().filter(|s|s.contains('=')) {
        if var.as_bytes().contains(&0) {return Err("NUL in env")}
        let mut bytes=var.as_bytes().to_vec();bytes.push(0);
        vars.push(push(&bytes)?);
    }
    let mut entropy=[0u8;16];
    if (unsafe{core::arch::x86_64::__cpuid(1)}).ecx & (1<<30)==0 {return Err("Linux AT_RANDOM unavailable")}
    for chunk in entropy.chunks_mut(8) {
        let mut value=0u64;
        if !(0..16).any(|_|unsafe{core::arch::x86_64::_rdrand64_step(&mut value)}==1) {return Err("Linux AT_RANDOM unavailable")}
        chunk.copy_from_slice(&value.to_le_bytes());
    }
    let random=push(&entropy)?;
    let platform=push(b"x86_64\0")?;
    let execfn=args.first().copied().unwrap_or(platform);
    let mut words=Vec::new();
    words.push(args.len() as u64);words.extend(args);words.push(0);
    words.extend(vars);words.push(0);
    for (tag,val) in [(3,phdr),(4,56),(5,u64::from(h.ph_count())),(6,4096),(7,0),(9,entry),
        (11,0),(12,0),(13,0),(14,0),(15,platform),(23,0),(25,random),(31,execfn),(0,0)] {
        words.push(tag);words.push(val);
    }
    let bytes:Vec<u8>=words.iter().flat_map(|w|w.to_le_bytes()).collect();
    let rsp=cursor.checked_sub(bytes.len() as u64).ok_or("Linux stack overflow")? & !15;
    if rsp<STACK_TOP-STACK_SIZE {return Err("Linux stack overflow")}
    space.write(rsp,&bytes).ok_or("Linux stack write")?;
    space.set_linux_abi();
    Ok((Context{rip:entry,rsp,rflags:0x202,..Context::default()},brk,0))
}
