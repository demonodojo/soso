//! Restricted native ELF linker. No Linux ABI, interpreter or constructors.
use super::*;
use alloc::{string::String, vec::Vec};

const SLOT: u64 = 32 * 1024 * 1024;
const MAX_OBJECTS: usize = 8;
const MAX_FILE: usize = 16 * 1024 * 1024;

struct Object {
    data: Vec<u8>,
    bias: u64,
    tags: BTreeMap<u64, u64>,
    needed: Vec<u64>,
}

fn word(bytes: &[u8], off: usize) -> Result<u32, &'static str> {
    let end = off.checked_add(4).ok_or("offset desbordado")?;
    Ok(u32::from_le_bytes(bytes.get(off..end).ok_or("tabla truncada")?
        .try_into().map_err(|_| "word inválido")?))
}

impl Object {
    fn new(data: Vec<u8>, bias: u64) -> Result<Self, &'static str> {
        if data.len() > MAX_FILE || !is_pie(&data) { return Err("DSO inválido"); }
        let elf = ElfFile::new(&data)?;
        check_exec(&elf)?;
        let loads = collect_load_phs(&elf, data.len() as u64, bias)?;
        if loads.is_empty() || loads.iter().any(|p| p.vaddr + p.memsz > bias + SLOT) {
            return Err("objeto fuera de su ventana");
        }
        let mut tags = BTreeMap::new();
        let mut needed = Vec::new();
        let mut seen = false;
        for ph in elf.program_iter() {
            if ph.get_type()? == Type::Load {
                let align = ph.align();
                if align > 1 && bias % align != 0 { return Err("alineación DSO"); }
            }
            if ph.get_type()? != Type::Dynamic { continue; }
            if seen { return Err("PT_DYNAMIC duplicado"); }
            seen = true;
            let table = file_slice(&data, ph.offset(), ph.file_size())?;
            if table.len() % 16 != 0 || table.len() > 65536 { return Err("PT_DYNAMIC inválido"); }
            let mut end = false;
            for off in (0..table.len()).step_by(16) {
                let tag = read_u64(table, off)?;
                let val = read_u64(table, off+8)?;
                match tag {
                    0 => { end = true; break; }
                    1 => { if needed.len() >= MAX_OBJECTS { return Err("demasiadas dependencias"); } needed.push(val); }
                    2..=11 | 14 | 20 | 21 | 23 | 24 | 0x6ffffef5 | 0x6ffffff9 => {
                        if tags.insert(tag,val).is_some() { return Err("tag duplicado"); }
                    }
                    30 if val & !8 == 0 => {},
                    0x6ffffffb if val & !(0x08000000 | 1) == 0 => {},
                    _ => return Err("tag dinámico no soportado"),
                }
            }
            if !end { return Err("PT_DYNAMIC sin DT_NULL"); }
        }
        Ok(Self { data, bias, tags, needed })
    }

    fn at(&self, addr: u64, len: u64) -> Result<&[u8], &'static str> {
        let elf = ElfFile::new(&self.data)?;
        let end = addr.checked_add(len).ok_or("dirección desbordada")?;
        for p in elf.program_iter() {
            if p.get_type()? != Type::Load { continue; }
            let start = p.virtual_addr();
            let limit = start.checked_add(p.file_size()).ok_or("segmento desbordado")?;
            if addr >= start && end <= limit {
                return file_slice(&self.data, p.offset().checked_add(addr-start).ok_or("offset desbordado")?, len);
            }
        }
        Err("tabla fuera de PT_LOAD")
    }

    fn tag(&self, tag: u64) -> Result<u64, &'static str> {
        self.tags.get(&tag).copied().ok_or("tag requerido ausente")
    }

    fn name(&self, off: u64) -> Result<&str, &'static str> {
        let size = self.tag(10)?;
        let strtab = self.at(self.tag(5)?, size)?;
        let tail = strtab.get(usize::try_from(off).map_err(|_| "offset nombre")?..).ok_or("offset nombre")?;
        let end = tail.iter().position(|&b| b == 0).ok_or("nombre sin terminador")?;
        core::str::from_utf8(&tail[..end]).map_err(|_| "nombre inválido")
    }

    fn count(&self) -> Result<u64, &'static str> {
        // SysV hash supplies an explicit symbol count. GNU-only hash is not yet supported.
        let header = self.at(self.tag(4)?, 8)?;
        let count = u64::from(word(header, 4)?);
        if count == 0 || count > 65536 || self.tag(11)? != 24 { return Err("dynsym inválido"); }
        self.at(self.tag(6)?, count * 24)?;
        Ok(count)
    }

    fn symbol(&self, index: u64) -> Result<(&str, u8, u8, u16, u64), &'static str> {
        if index >= self.count()? { return Err("índice dynsym"); }
        let addr = self.tag(6)?.checked_add(index * 24).ok_or("dynsym desbordado")?;
        let s = self.at(addr, 24)?;
        Ok((self.name(u64::from(word(s,0)?))?, s[4], s[5],
            u16::from_le_bytes([s[6],s[7]]), read_u64(s,8)?))
    }

    fn address(&self, value: u64) -> Result<u64, &'static str> {
        let addr = self.bias.checked_add(value).ok_or("símbolo desbordado")?;
        let elf = ElfFile::new(&self.data)?;
        let loads = collect_load_phs(&elf, self.data.len() as u64, self.bias)?;
        if !loads.iter().any(|p| addr >= p.vaddr && addr < p.vaddr + p.memsz) {
            return Err("símbolo fuera de PT_LOAD");
        }
        Ok(addr)
    }
}

fn resolve(objects: &[Object], obj: &Object, index: u64) -> Result<u64, &'static str> {
    let (name, info, vis, section, value) = obj.symbol(index)?;
    if !matches!(info & 15, 0 | 1 | 2) { return Err("tipo de símbolo no soportado"); }
    if section != 0 && (info >> 4 == 0 || vis & 3 != 0) {
        if section >= 0xff00 { return Err("sección especial no soportada"); }
        return obj.address(value);
    }
    let mut weak = None;
    for candidate in objects {
        if !candidate.tags.contains_key(&6) { continue; }
        for i in 1..candidate.count()? {
            let (n, binding, visibility, sec, val) = candidate.symbol(i)?;
            if n != name || sec == 0 || visibility & 3 != 0 ||
                !matches!(binding & 15, 0 | 1 | 2) { continue; }
            if sec >= 0xff00 { return Err("sección especial no soportada"); }
            match binding >> 4 {
                1 => return candidate.address(val),
                2 if weak.is_none() => weak = Some(candidate.address(val)?),
                _ => {}
            }
        }
    }
    weak.or_else(|| if info >> 4 == 2 { Some(0) } else { None }).ok_or("símbolo indefinido")
}

fn relocations(objects: &[Object], obj: &Object) -> Result<Vec<(u64,u64)>, &'static str> {
    let elf = ElfFile::new(&obj.data)?;
    let loads = collect_load_phs(&elf, obj.data.len() as u64, obj.bias)?;
    let mut tables = Vec::new();
    if obj.tags.contains_key(&7) || obj.tags.contains_key(&8) || obj.tags.contains_key(&9) {
        if obj.tag(9)? != 24 { return Err("DT_RELAENT inválido"); }
        tables.push((obj.tag(7)?, obj.tag(8)?));
    }
    if obj.tags.contains_key(&23) || obj.tags.contains_key(&2) || obj.tags.contains_key(&20) {
        if obj.tag(20)? != 7 { return Err("PLT no RELA"); }
        tables.push((obj.tag(23)?,obj.tag(2)?));
    }
    let mut out = Vec::new();
    for (addr,len) in tables {
        if len % 24 != 0 || len / 24 > 65536 { return Err("RELA inválido"); }
        let bytes = obj.at(addr,len)?;
        for off in (0..bytes.len()).step_by(24) {
            let target = obj.bias.checked_add(read_u64(bytes,off)?).ok_or("relocación desbordada")?;
            let end = target.checked_add(8).ok_or("relocación desbordada")?;
            if !loads.iter().any(|p| p.write && !p.exec && target >= p.vaddr && end <= p.vaddr+p.memsz) {
                return Err("relocación fuera de datos escribibles");
            }
            let info = read_u64(bytes,off+8)?;
            let index = info >> 32;
            let addend = read_u64(bytes,off+16)? as i64;
            let value = match info as u32 {
                8 if index == 0 => obj.bias.checked_add_signed(addend),
                1 if index != 0 => resolve(objects,obj,index)?.checked_add_signed(addend),
                6 | 7 if index != 0 && addend == 0 => Some(resolve(objects,obj,index)?),
                _ => return Err("relocación no soportada"),
            }.ok_or("valor de relocación desbordado")?;
            out.push((target,value));
        }
    }
    Ok(out)
}

pub fn load_linked<F>(space: &AddrSpace, data: &[u8], mut fetch: F) -> Result<(u64,u64,u64), &'static str>
where F: FnMut(&str) -> Result<Vec<u8>, &'static str> {
    if !is_pie(data) { return load(space,data); }
    let main = Object::new(data.to_vec(), USER_BASE)?;
    if main.needed.is_empty() { return load(space,data); }
    let mut objects = alloc::vec![main];
    let mut names: Vec<String> = Vec::new();
    let mut i = 0;
    while i < objects.len() {
        let deps: Vec<String> = objects[i].needed.iter().map(|&off|
            objects[i].name(off).map(String::from)).collect::<Result<_,_>>()?;
        for name in deps {
            if name.is_empty() || name.len() > 128 || !name.bytes().all(|b|
                b.is_ascii_alphanumeric() || matches!(b,b'.'|b'_'|b'-')) ||
                name == "." || name == ".." { return Err("nombre DSO inválido"); }
            if names.contains(&name) { continue; }
            if objects.len() >= MAX_OBJECTS { return Err("demasiados objetos"); }
            let bias = USER_BASE + SLOT * objects.len() as u64;
            objects.push(Object::new(fetch(&name)?,bias)?);
            names.push(name);
        }
        i += 1;
    }
    let main_elf = ElfFile::new(&objects[0].data)?;
    let entry = main_elf.header.pt2.entry_point().checked_add(USER_BASE).ok_or("entry desbordada")?;
    let loads = collect_load_phs(&main_elf, objects[0].data.len() as u64, USER_BASE)?;
    if !entry_in_exec_load(entry,&loads) { return Err("entry inválida"); }
    let all = objects.iter().map(|o| relocations(&objects,o)).collect::<Result<Vec<_>,_>>()?;
    let mut brk = USER_BASE;
    for (object,relocs) in objects.iter().zip(all) {
        let elf = ElfFile::new(&object.data)?;
        let (_,end,_) = map_image(space,&object.data,&elf,object.bias,entry,relocs)?;
        brk = brk.max(end);
    }
    Ok((entry,brk,0))
}
