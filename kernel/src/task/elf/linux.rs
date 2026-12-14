//! L1: explicitly marked ELFOSABI_LINUX static ET_EXEC images.
use super::*;
use alloc::{string::String,vec::Vec};
use crate::task::{Context,addrspace::{STACK_TOP,STACK_SIZE}};

pub fn marked(data:&[u8])->bool {
    data.starts_with(b"\x7fELF\x02\x01") && data.get(7)==Some(&3)
}

pub fn spawn(space:&AddrSpace,data:&[u8],argv:&[String],env:&str,credentials:crate::task::Credentials,mut fetch:impl FnMut(&str)->Result<Vec<u8>, &'static str>)
    ->Result<(Context,u64,u64), &'static str> {
    if !marked(data) {return Err("Linux ABI marker absent")}
    let elf=ElfFile::new(data)?;
    let fixed=check_exec_mode(&elf,true)?;
    let mut interp=None;
    for p in elf.program_iter() {
        if p.get_type()?!=Type::Interp {continue}
        if interp.is_some() || p.file_size()>256 {return Err("invalid Linux interpreter")}
        let bytes=file_slice(data,p.offset(),p.file_size())?;
        let name=core::str::from_utf8(bytes.strip_suffix(&[0]).ok_or("interpreter NUL")?).map_err(|_|"interpreter UTF8")?;
        if !matches!(name,"/lib/ld-musl-x86_64.so.1"|"/lib64/ld-linux-x86-64.so.2") {return Err("unsupported Linux interpreter")}
        interp=Some(name);
    }
    if interp.is_none() && fixed!=0 {return Err("static PIE not supported")}
    let bias=if fixed==0 {0} else {super::aslr::choose(USER_BASE,0x1000_0000,0x2000000,super::aslr::alignment(&elf)?)?};
    let loads=collect_load_phs(&elf,data.len() as u64,bias)?;
    if loads.iter().any(|p|p.vaddr+p.memsz>0x4000_0000) {return Err("Linux app outside window")}
    let entry=h_entry(&elf,bias)?;
    if !entry_in_exec_load(entry,&loads) {return Err("Linux entry invalid")}
    let h=&elf.header.pt2;
    let phsize=u64::from(h.ph_count())*56;
    let phoff=h.ph_offset();
    let mut phdr=None;
    for p in elf.program_iter() {
        let ty=p.get_type()?;
        if interp.is_none() && ty==Type::Dynamic {return Err("static dynamic unsupported")}
        if ty==Type::Load && phoff>=p.offset() &&
            phoff.checked_add(phsize).is_some_and(|end|p.offset().checked_add(p.file_size()).is_some_and(|limit|end<=limit)) {
            phdr=p.virtual_addr().checked_add(bias).and_then(|v|v.checked_add(phoff-p.offset()));
        }
    }
    let phdr=phdr.ok_or("Linux program headers not mapped")?;
    let (start,brk,at_base)=if let Some(name)=interp {
        let bytes=fetch(name)?;
        if bytes.len()>16*1024*1024 || !is_pie(&bytes) {return Err("invalid Linux loader")}
        let loader=ElfFile::new(&bytes)?;
        check_exec_mode(&loader,true)?;
        if loader.program_iter().any(|p|p.get_type()==Ok(Type::Interp)) {return Err("nested interpreter")}
        let base=super::aslr::choose(0x4000_0000,0x4800_0000,0x2000000,super::aslr::alignment(&loader)?)?;
        let ldloads=collect_load_phs(&loader,bytes.len() as u64,base)?;
        let ldentry=h_entry(&loader,base)?;
        if ldloads.iter().any(|p|p.vaddr+p.memsz>base+0x2000000) || !entry_in_exec_load(ldentry,&ldloads) {return Err("loader window invalid")}
        // The Linux interpreter performs its own relocations and TLS setup.
        let (_,app_end,_)=map_image(space,data,&elf,bias,entry,Vec::new())?;
        let (_,ld_end,_)=map_image(space,&bytes,&loader,base,ldentry,Vec::new())?;
        (ldentry,app_end.max(ld_end),base)
    } else {
        // Static Linux libc initializes PT_TLS itself from AT_PHDR; do not install native TLS.
        let (_,end,_)=map_image(space,data,&elf,bias,entry,Vec::new())?;
        (entry,end,0)
    };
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
    for (tag,val) in [(3,phdr),(4,56),(5,u64::from(h.ph_count())),(6,4096),(7,at_base),(9,entry),
        (11,credentials.uid() as u64),(12,credentials.uid() as u64),(13,credentials.gid() as u64),(14,credentials.gid() as u64),(15,platform),(23,0),(25,random),(31,execfn),(0,0)] {
        words.push(tag);words.push(val);
    }
    let bytes:Vec<u8>=words.iter().flat_map(|w|w.to_le_bytes()).collect();
    let rsp=cursor.checked_sub(bytes.len() as u64).ok_or("Linux stack overflow")? & !15;
    if rsp<STACK_TOP-STACK_SIZE {return Err("Linux stack overflow")}
    space.write(rsp,&bytes).ok_or("Linux stack write")?;
    space.set_linux_abi();
    Ok((Context{rip:start,rsp,rflags:0x202,..Context::default()},brk,0))
}

fn h_entry(elf:&ElfFile<'_>,bias:u64)->Result<u64,&'static str>{elf.header.pt2.entry_point().checked_add(bias).ok_or("Linux entry overflow")}
