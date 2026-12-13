//! Native PT_INTERP bootstrap. The interpreter, not the kernel, owns the
//! application's relocations and dependency resolution.
use super::*;
use alloc::vec::Vec;

const LIMIT: usize = 16 * 1024 * 1024;
const INTERP_BASE: u64 = 0x4000_0000;
const WINDOW: u64 = 32 * 1024 * 1024;

pub fn has_interp(data: &[u8]) -> bool {
    if !data.starts_with(b"\x7fELF\x02\x01") { return false; }
    let Ok(elf) = ElfFile::new(data) else { return false };
    if check_exec_mode(&elf,true).is_err() { return false; }
    elf.program_iter().any(|p| p.get_type() == Ok(Type::Interp))
}

fn interpreter_path<'a>(elf: &ElfFile<'a>) -> Result<&'a str, &'static str> {
    let mut found = None;
    for p in elf.program_iter() {
        if p.get_type()? != Type::Interp { continue; }
        if found.is_some() || p.file_size() < 2 || p.file_size() > 256 {
            return Err("PT_INTERP inválido");
        }
        let bytes = file_slice(elf.input,p.offset(),p.file_size())?;
        let path = core::str::from_utf8(bytes.strip_suffix(&[0]).ok_or("PT_INTERP sin NUL")?)
            .map_err(|_| "PT_INTERP UTF8")?;
        // Reserve a native interpreter namespace; never run Linux ld.so
        // using the Soso syscall ABI by accident.
        if !path.starts_with("/lib/ld-soso") || !path.ends_with(".so") ||
            !path[5..].bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b,b'.'|b'-'|b'_')) {
            return Err("intérprete no nativo");
        }
        found=Some(path);
    }
    found.ok_or("PT_INTERP ausente")
}

/// Returns interpreter entry, brk, application entry and metadata address.
pub fn load_interpreted<F>(space: &AddrSpace, data: &[u8], mut fetch: F)
    -> Result<(u64,u64,u64,u64), &'static str>
where F: FnMut(&str) -> Result<Vec<u8>, &'static str> {
    if data.len()>LIMIT { return Err("ELF demasiado grande"); }
    let app=ElfFile::new(data)?;
    let fixed=check_exec_mode(&app,true)?;
    let bias=if fixed==0 {0} else {super::aslr::choose(USER_BASE,0x1000_0000,WINDOW,super::aslr::alignment(&app)?)?};
    let path=interpreter_path(&app)?;
    // The existing fetch function resolves /lib relative to the child's root.
    let bytes=fetch(&path[5..])?;
    if bytes.len()>LIMIT || !is_pie(&bytes) { return Err("intérprete inválido"); }
    let loader=ElfFile::new(&bytes)?;
    check_exec(&loader)?;
    let interp_base=super::aslr::choose(INTERP_BASE,0x4800_0000,WINDOW+4096,super::aslr::alignment(&loader)?)?;
    let app_loads=collect_load_phs(&app,data.len() as u64,bias)?;
    let ld_loads=collect_load_phs(&loader,bytes.len() as u64,interp_base)?;
    if app_loads.is_empty() || app_loads.iter().any(|p| p.vaddr+p.memsz>0x4000_0000) ||
        ld_loads.is_empty() || ld_loads.iter().any(|p|p.vaddr+p.memsz>interp_base+WINDOW) {
        return Err("ventanas ELF solapadas o inválidas");
    }
    // TLS and W+X remain unsupported for interpreted startup.
    for p in app.program_iter() {
        if p.get_type()? == Type::Tls {return Err("TLS interpretado no soportado")}
    }
    for p in loader.program_iter() {
        if p.get_type()? == Type::Tls {return Err("TLS del intérprete no soportado")}
        if p.get_type()? == Type::Load && p.align()>1 && interp_base%p.align()!=0 {
            return Err("alineación intérprete");
        }
    }
    let app_entry=app.header.pt2.entry_point().checked_add(bias).ok_or("entry overflow")?;
    let ld_entry=loader.header.pt2.entry_point().checked_add(interp_base).ok_or("entry overflow")?;
    if !entry_in_exec_load(app_entry,&app_loads) || !entry_in_exec_load(ld_entry,&ld_loads) {
        return Err("entry inválida");
    }
    // Locate the in-memory program header table, needed by a userspace linker.
    let h=&app.header.pt2;
    let size=u64::from(h.ph_count())*56;
    let end=h.ph_offset().checked_add(size).ok_or("PHDR overflow")?;
    let mut phdr=None;
    for p in app.program_iter() {
        if p.get_type()? != Type::Load {continue}
        if h.ph_offset()>=p.offset() && end<=p.offset().checked_add(p.file_size()).ok_or("PHDR overflow")? {
            phdr=Some(bias+p.virtual_addr()+h.ph_offset()-p.offset());
            break;
        }
    }
    let phdr=phdr.ok_or("PHDR no mapeado")?;
    let reloc=relative_relocations(&loader,&bytes,interp_base,&ld_loads)?;
    // App relocations are intentionally deferred to the interpreter.
    let (_,app_end,_)=map_image(space,data,&app,bias,app_entry,Vec::new())?;
    let (_,ld_end,_)=map_image(space,&bytes,&loader,interp_base,ld_entry,reloc)?;
    let meta=ld_end;
    let brk=meta.checked_add(4096).ok_or("metadata overflow")?;
    if brk>BRK_MAX {return Err("metadata fuera de rango")}
    // Native startup metadata: magic, version, AT_ENTRY, AT_PHDR,
    // AT_PHENT, AT_PHNUM, AT_BASE, main load bias, main brk.
    let words=[0x534f534f494e5450u64,1,app_entry,phdr,56,u64::from(h.ph_count()),interp_base,bias,app_end];
    let mut buf=Vec::new();
    for word in words {buf.extend_from_slice(&word.to_le_bytes());}
    space.ensure_mapped_prot(meta,UserProt::R).ok_or("metadata memoria")?;
    space.write(meta,&buf).ok_or("metadata escritura")?;
    Ok((ld_entry,brk,app_entry,meta))
}
