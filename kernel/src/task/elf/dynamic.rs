//! Restricted native ELF linker. Native lifecycle callbacks are supplied to the CRT; no Linux ABI or interpreter.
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
    symbol_count: Option<u64>,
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
                    2..=14 | 20 | 21 | 23..=28 | 32 | 33 | 0x6ffffef5 | 0x6ffffff9 | 0x6ffffff0 | 0x6ffffffc | 0x6ffffffd | 0x6ffffffe | 0x6fffffff => {
                        if tags.insert(tag,val).is_some() { return Err("tag duplicado"); }
                    }
                    30 if val & !8 == 0 => {},
                    0x6ffffffb if val & !(0x08000000 | 1) == 0 => {},
                    _ => return Err("tag dinámico no soportado"),
                }
            }
            if !end { return Err("PT_DYNAMIC sin DT_NULL"); }
        }
        let mut object = Self { data, bias, tags, needed, symbol_count: None };
        if object.tags.contains_key(&6) {
            object.symbol_count = Some(object.compute_count()?);
        }
        object.validate_versions()?;
        Ok(object)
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

    fn compute_count(&self) -> Result<u64, &'static str> {
        let count = if let Some(&addr) = self.tags.get(&4) {
            u64::from(word(self.at(addr, 8)?, 4)?)
        } else {
            // GNU hash: derive the last symbol from bounded bucket/chain walks.
            let addr = self.tag(0x6ffffef5)?;
            let h = self.at(addr, 16)?;
            let buckets = u64::from(word(h, 0)?);
            let first = u64::from(word(h, 4)?);
            let bloom = u64::from(word(h, 8)?);
            if buckets == 0 || buckets > 65536 || bloom == 0 || bloom > 65536 || first > 65536 {
                return Err("GNU hash inválido");
            }
            let start = addr.checked_add(16 + bloom * 8).ok_or("GNU hash desbordado")?;
            let table = self.at(start, buckets * 4)?;
            let chains = start.checked_add(buckets * 4).ok_or("GNU hash desbordado")?;
            let mut last = first;
            let mut budget = 65536u64;
            for off in (0..table.len()).step_by(4) {
                let mut sym = u64::from(word(table, off)?);
                if sym == 0 { continue; }
                if sym < first { return Err("bucket GNU inválido"); }
                loop {
                    if sym >= 65536 || budget == 0 { return Err("cadena GNU inválida"); }
                    budget -= 1;
                    let loc = chains.checked_add((sym-first)*4).ok_or("GNU hash desbordado")?;
                    let value = word(self.at(loc,4)?,0)?;
                    last = last.max(sym+1);
                    if value & 1 != 0 { break; }
                    sym += 1;
                }
            }
            last
        };
        if count == 0 || count > 65536 || self.tag(11)? != 24 { return Err("dynsym inválido"); }
        self.at(self.tag(6)?, count * 24)?;
        Ok(count)
    }

    fn count(&self) -> Result<u64, &'static str> {
        self.symbol_count.ok_or("dynsym ausente")
    }

    fn symbol(&self, index: u64) -> Result<(&str, u8, u8, u16, u64), &'static str> {
        if index >= self.count()? { return Err("índice dynsym"); }
        let addr = self.tag(6)?.checked_add(index * 24).ok_or("dynsym desbordado")?;
        let s = self.at(addr, 24)?;
        Ok((self.name(u64::from(word(s,0)?))?, s[4], s[5],
            u16::from_le_bytes([s[6],s[7]]), read_u64(s,8)?))
    }


    fn version_index(&self, index: u64) -> Result<u16, &'static str> {
        if let Some(&addr) = self.tags.get(&0x6ffffff0) {
            let at = addr.checked_add(index.checked_mul(2).ok_or("versym overflow")?).ok_or("versym overflow")?;
            let s = self.at(at,2)?;
            Ok(u16::from_le_bytes([s[0],s[1]]))
        } else { Ok(1) }
    }

    // ELF version indices are local to each object; compare version names,
    // never the numerical indices of different objects.
    fn versions(&self, definitions: bool) -> Result<BTreeMap<u16, &str>, &'static str> {
        let (base_tag,count_tag) = if definitions {(0x6ffffffc,0x6ffffffd)} else {(0x6ffffffe,0x6fffffff)};
        let mut out = BTreeMap::new();
        let (mut addr,count) = match (self.tags.get(&base_tag),self.tags.get(&count_tag)) {
            (None,None) => return Ok(out),
            (Some(&a),Some(&n)) if n > 0 && n <= 1024 => (a,n),
            _ => return Err("version table invalid"),
        };
        for i in 0..count {
            let h = self.at(addr,if definitions {20} else {16})?;
            let half = |off: usize| u16::from_le_bytes([h[off],h[off+1]]);
            if half(0) != 1 { return Err("version format"); }
            let n = half(if definitions {6} else {2});
            if n == 0 || n > 1024 { return Err("version aux count"); }
            let aux_offset = word(h,if definitions {12} else {8})?;
            if aux_offset < if definitions {20} else {16} { return Err("version aux offset"); }
            let mut aux = addr.checked_add(u64::from(aux_offset)).ok_or("version overflow")?;
            for j in 0..n {
                let a = self.at(aux,if definitions {8} else {16})?;
                let (index,name,next) = if definitions {
                    (half(4)&0x7fff,word(a,0)?,word(a,4)?)
                } else {
                    (u16::from_le_bytes([a[6],a[7]])&0x7fff,word(a,8)?,word(a,12)?)
                };
                if !definitions || j == 0 {
                    let name = self.name(u64::from(name))?;
                    if name.is_empty() || index == 0 || (!definitions && index < 2) ||
                        out.insert(index,name).is_some() { return Err("version index invalid"); }
                }
                if j+1 < n {
                    if next < if definitions {8} else {16} { return Err("version aux next"); }
                    aux = aux.checked_add(u64::from(next)).ok_or("version overflow")?;
                } else if next != 0 { return Err("version aux tail"); }
            }
            let next = word(h,if definitions {16} else {12})?;
            if i+1 < count {
                if next < if definitions {20} else {16} { return Err("version next"); }
                addr = addr.checked_add(u64::from(next)).ok_or("version overflow")?;
            } else if next != 0 { return Err("version tail"); }
        }
        Ok(out)
    }

    fn validate_versions(&self) -> Result<(), &'static str> {
        let defs = self.versions(true)?;
        let needs = self.versions(false)?;
        if let Some(&addr) = self.tags.get(&0x6ffffff0) {
            let count = self.count()?;
            self.at(addr,count*2)?;
            for i in 0..count {
                let index = self.version_index(i)? & 0x7fff;
                if index > 1 {
                    let (_,_,_,section,_) = self.symbol(i)?;
                    if !(if section == 0 {needs.contains_key(&index)} else {defs.contains_key(&index)}) {
                        return Err("unknown symbol version");
                    }
                }
            }
        } else if !defs.is_empty() || !needs.is_empty() { return Err("DT_VERSYM missing"); }
        Ok(())
    }

    fn symbol_version(&self, index: u64, defined: bool) -> Result<Option<&str>, &'static str> {
        let id = self.version_index(index)? & 0x7fff;
        if id <= 1 { return Ok(None); }
        self.versions(defined)?.get(&id).copied().map(Some).ok_or("unknown symbol version")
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
    let required = obj.symbol_version(index, section != 0)?;
    let mut weak = None;
    for candidate in objects {
        if !candidate.tags.contains_key(&6) { continue; }
        for i in 1..candidate.count()? {
            let (n, binding, visibility, sec, val) = candidate.symbol(i)?;
            if n != name || sec == 0 || visibility & 3 != 0 ||
                !matches!(binding & 15, 0 | 1 | 2) { continue; }
            let provided = candidate.symbol_version(i,true)?;
            if let Some(required) = required {
                if provided != Some(required) { continue; }
            } else if candidate.version_index(i)? & 0x8000 != 0 { continue; }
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

fn relocations(objects: &[Object], obj: &Object, layout: &super::tls::Layout) -> Result<Vec<(u64,u64)>, &'static str> {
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
                18 if index != 0 => {
                    let (name, info, vis, sec, val) = obj.symbol(index)?;
                    if info & 15 != 6 { return Err("TPOFF64 requires STT_TLS"); }
                    let mut found = None;
                    if sec != 0 && (info >> 4 == 0 || vis & 3 != 0) {
                        let j = objects.iter().position(|o| core::ptr::eq(o,obj)).ok_or("TLS object")?;
                        found = Some((j,val));
                    } else {
                        let required = obj.symbol_version(index,sec != 0)?;
                        for (j,o) in objects.iter().enumerate() {
                            if !o.tags.contains_key(&6) {continue}
                            for k in 1..o.count()? {
                                let (n,i,v,s,value)=o.symbol(k)?;
                                if n==name && i&15==6 && i>>4==1 && v&3==0 && s!=0 && s<0xff00 &&
                                    (if let Some(ver)=required {o.symbol_version(k,true)?==Some(ver)}
                                     else {o.version_index(k)?&0x8000==0}) {
                                    found=Some((j,value));break;
                                }
                            }
                            if found.is_some(){break}
                        }
                    }
                    let (j,v)=found.ok_or("TLS symbol unresolved")?;
                    let m=layout.modules[j].as_ref().ok_or("TLS module absent")?;
                    if v>=m.size {return Err("TLS symbol outside template")}
                    Some(m.offset.checked_add(v as i64).and_then(|x|x.checked_add(addend)).ok_or("TLS offset overflow")? as u64)
                }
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

pub fn load_linked<F>(space: &AddrSpace, data: &[u8], mut fetch: F) -> Result<(u64,u64,u64,u64,u64), &'static str>
where F: FnMut(&str) -> Result<Vec<u8>, &'static str> {
    if !is_pie(data) { return load(space,data).map(|(e,b,t)| (e,b,t,0,0)); }
    let header = ElfFile::new(data)?;
    check_exec(&header)?;
    let base = super::aslr::choose(USER_BASE,0x1000_0000,SLOT,super::aslr::alignment(&header)?)?;
    let main = Object::new(data.to_vec(), base)?;
    // Even a standalone PIE may contain RELRO; use the common mapper.

    let mut objects = alloc::vec![main];
    let mut names: Vec<String> = Vec::new();
    let mut edges: Vec<Vec<usize>> = Vec::new();
    let mut i = 0;
    while i < objects.len() {
        let deps: Vec<String> = objects[i].needed.iter().map(|&off|
            objects[i].name(off).map(String::from)).collect::<Result<_,_>>()?;
        let mut children = Vec::new();
        for name in deps {
            if name.is_empty() || name.len() > 128 || !name.bytes().all(|b|
                b.is_ascii_alphanumeric() || matches!(b,b'.'|b'_'|b'-')) ||
                name == "." || name == ".." { return Err("nombre DSO inválido"); }
            if let Some(pos) = names.iter().position(|n| n == &name) { children.push(pos+1); continue; }
            if objects.len() >= MAX_OBJECTS { return Err("demasiados objetos"); }
            let bytes=fetch(&name)?;
            // Each dependency owns a disjoint 64 MiB arena.
            let start=0x1000_0000 + (objects.len() as u64-1)*2*SLOT;
            let header=ElfFile::new(&bytes)?;
            check_exec(&header)?;
            let bias=super::aslr::choose(start,start+2*SLOT,SLOT,super::aslr::alignment(&header)?)?;
            objects.push(Object::new(bytes,bias)?);
            names.push(name);
            children.push(objects.len()-1);
        }
        edges.push(children);
        i += 1;
    }
    let main_elf = ElfFile::new(&objects[0].data)?;
    let entry = main_elf.header.pt2.entry_point().checked_add(base).ok_or("entry desbordada")?;
    let loads = collect_load_phs(&main_elf, objects[0].data.len() as u64, base)?;
    if !entry_in_exec_load(entry,&loads) { return Err("entry inválida"); }
    let mut tls_layout = super::tls::Layout::new();
    for o in &objects { tls_layout.add(&o.data)?; }
    let all = objects.iter().map(|o| relocations(&objects,o,&tls_layout)).collect::<Result<Vec<_>,_>>()?;
    let mut brk = USER_BASE;
    for (object,relocs) in objects.iter().zip(all) {
        let elf = ElfFile::new(&object.data)?;
        let (_,end,_) = map_image(space,&object.data,&elf,object.bias,entry,relocs)?;
        seal_relro(space, object, &elf)?;
        brk = brk.max(end);
    }
    let (init,fini,end) = lifecycle(space,&objects,&edges,brk)?;
    let tls_base = if tls_layout.present() {
        space.install_elf_tls(tls_layout).ok_or("TLS allocation")?
    } else {0};
    Ok((entry,end,tls_base,init,fini))
}

// GNU_RELRO protects complete pages after eager relocations. Reject ranges
// outside writable non-executable PT_LOAD rather than touching other objects.
fn seal_relro(space: &AddrSpace, obj: &Object, elf: &ElfFile<'_>) -> Result<(), &'static str> {
    let loads = collect_load_phs(elf, obj.data.len() as u64, obj.bias)?;
    // Inspect raw headers: GNU_RELRO is a platform-specific type.
    let h = &elf.header.pt2;
    for i in 0..u64::from(h.ph_count()) {
        let off = h.ph_offset().checked_add(i*56).ok_or("RELRO header")?;
        let p = file_slice(&obj.data,off,56)?;
        if word(p,0)? != 0x6474e552 { continue; }
        let start = obj.bias.checked_add(read_u64(p,16)?).ok_or("RELRO desbordado")?;
        let end = start.checked_add(read_u64(p,40)?).ok_or("RELRO desbordado")?;
        if start == end { continue; }
        if !loads.iter().any(|l| l.write && !l.exec && start >= l.vaddr && end <= l.vaddr+l.memsz) {
            return Err("RELRO fuera de datos");
        }
        let first = start.next_multiple_of(4096);
        let last = end & !4095;
        if first < last {
            space.set_prot(first,last-first,UserProt::R,false).ok_or("RELRO mprotect")?;
        }
    }
    Ok(())
}

fn lifecycle(space: &AddrSpace, objects: &[Object], edges: &[Vec<usize>], brk: u64)
    -> Result<(u64,u64,u64), &'static str> {
    fn visit(i: usize, edges: &[Vec<usize>], seen: &mut [u8], order: &mut Vec<usize>) {
        if seen[i] != 0 { return; }
        seen[i] = 1;
        for &j in &edges[i] { visit(j,edges,seen,order); }
        seen[i] = 2;
        order.push(i);
    }
    let mut order = Vec::new();
    visit(0,edges,&mut alloc::vec![0;objects.len()],&mut order);
    let mut init = Vec::new();
    let mut fini = Vec::new();
    let executable = |addr: u64| -> bool {
        objects.iter().any(|o| ElfFile::new(&o.data).ok().is_some_and(|e|
            collect_load_phs(&e,o.data.len() as u64,o.bias).ok().is_some_and(|p| entry_in_exec_load(addr,&p))))
    };
    let array = |o: &Object, tag: u64, size: u64| -> Result<Vec<u64>, &'static str> {
        let (addr,len) = match (o.tags.get(&tag),o.tags.get(&size)) {
            (None,None) => return Ok(Vec::new()),
            (Some(&a),Some(&n)) if n%8==0 && n<=8192 => (a,n),
            _ => return Err("lifecycle array invalid"),
        };
        // Require file-backed range in this object; read relocated pointers.
        o.at(addr,len)?;
        let mut result = Vec::new();
        for off in (0..len).step_by(8) {
            let mut b=[0u8;8];
            let va=o.bias.checked_add(addr).and_then(|v|v.checked_add(off)).ok_or("lifecycle overflow")?;
            space.read(va,&mut b).ok_or("lifecycle read")?;
            let ptr=u64::from_le_bytes(b);
            if ptr==0 || ptr==u64::MAX { continue; }
            if !executable(ptr) { return Err("lifecycle callback not executable"); }
            result.push(ptr);
        }
        Ok(result)
    };
    let single = |o: &Object, tag: u64| -> Result<Option<u64>, &'static str> {
        let Some(&v)=o.tags.get(&tag) else {return Ok(None)};
        if v==0 {return Ok(None)}
        let ptr=o.bias.checked_add(v).ok_or("lifecycle overflow")?;
        if !executable(ptr) {return Err("lifecycle callback not executable")}
        Ok(Some(ptr))
    };
    init.extend(array(&objects[0],32,33)?);
    for &i in &order {
        let o=&objects[i];
        if i!=0 && (o.tags.contains_key(&32)||o.tags.contains_key(&33)) {return Err("DSO preinit invalid")}
        init.extend(single(o,12)?);
        init.extend(array(o,25,27)?);
    }
    for &i in order.iter().rev() {
        let o=&objects[i];
        fini.extend(array(o,26,28)?.into_iter().rev());
        fini.extend(single(o,13)?);
    }
    if init.is_empty() && fini.is_empty() {return Ok((0,0,brk))}
    // Read-only, zero-terminated callback vectors. CRT calls in ring 3.
    let mut bytes=Vec::new();
    for &v in &init {bytes.extend_from_slice(&v.to_le_bytes());}
    bytes.extend_from_slice(&0u64.to_le_bytes());
    let fini_offset=bytes.len() as u64;
    for &v in &fini {bytes.extend_from_slice(&v.to_le_bytes());}
    bytes.extend_from_slice(&0u64.to_le_bytes());
    let end=brk.checked_add((bytes.len() as u64).next_multiple_of(4096)).ok_or("lifecycle overflow")?;
    if end>BRK_MAX {return Err("lifecycle range")}
    for va in (brk..end).step_by(4096) {
        space.ensure_mapped_prot(va,UserProt::R).ok_or("lifecycle memory")?;
    }
    space.write(brk,&bytes).ok_or("lifecycle write")?;
    Ok((brk,brk+fini_offset,end))
}

// Runtime local libraries: intentionally NODELETE until all callers can be
// proven quiescent. No global interposition or startup-graph mutation.
const RUNTIME_BASE: u64 = 0x4800_0000;
const RUNTIME_SLOTS: usize = 8;

struct RuntimeObject {
    name: String,
    object: Object,
    refs: u64,
    handle: u64,
}

pub(crate) struct RuntimeLibraries {
    objects: Vec<RuntimeObject>,
    next_handle: u64,
}

impl RuntimeLibraries {
    pub fn new() -> Self {
        Self { objects: Vec::new(), next_handle: 1 }
    }

    pub fn open(&mut self, space: &AddrSpace, name: &str, data: Vec<u8>) -> Result<u64, &'static str> {
        if let Some(o) = self.objects.iter_mut().find(|o| o.name == name) {
            if o.refs == 0 {
                o.handle = self.next_handle;
                self.next_handle = self.next_handle.checked_add(1).ok_or("handle overflow")?;
            }
            o.refs = o.refs.checked_add(1).ok_or("reference overflow")?;
            return Ok(o.handle);
        }
        if self.objects.len() >= RUNTIME_SLOTS { return Err("runtime library limit"); }
        let start=RUNTIME_BASE+SLOT*self.objects.len() as u64;
        let elf=ElfFile::new(&data)?;
        check_exec(&elf)?;
        let align=super::aslr::alignment(&elf)?;
        let span=elf.program_iter().filter(|p|p.get_type()==Ok(Type::Load))
            .map(|p|p.virtual_addr().checked_add(p.mem_size()).ok_or("runtime span overflow"))
            .collect::<Result<Vec<_>,_>>()?.into_iter().max().ok_or("runtime PT_LOAD absent")?;
        let bias=super::aslr::choose(start,start+SLOT,span.checked_next_multiple_of(4096).ok_or("runtime span overflow")?,align)?;
        let object = Object::new(data,bias)?;
        if !object.needed.is_empty() || [12,13,25,26,27,28,32,33].iter().any(|t|object.tags.contains_key(t)) {
            return Err("runtime dependency or lifecycle unsupported");
        }
        let mut layout = super::tls::Layout::new();
        layout.add(&object.data)?;
        if layout.present() { return Err("runtime TLS unsupported"); }
        let relocs = relocations(core::slice::from_ref(&object),&object,&layout)?;
        let elf = ElfFile::new(&object.data)?;
        let loads = collect_load_phs(&elf,object.data.len() as u64,bias)?;
        // Never overwrite an existing mapping. The range is below BRK_MAX;
        // the heap allocator must reserve it separately.
        for p in &loads {
            for va in (p.vaddr & !4095..(p.vaddr+p.memsz).next_multiple_of(4096)).step_by(4096) {
                if space.is_mapped(va) || space.find_mmap_region(va).is_some() { return Err("runtime mapping collision"); }
            }
        }
        let result = map_image(space,&object.data,&elf,bias,0,relocs)
            .and_then(|_|seal_relro(space,&object,&elf));
        if let Err(e) = result {
            for p in &loads {
                let start=p.vaddr & !4095;
                space.unmap_range(start,(p.vaddr+p.memsz).next_multiple_of(4096)-start);
            }
            return Err(e);
        }
        let handle=self.next_handle;
        self.next_handle=self.next_handle.checked_add(1).ok_or("handle overflow")?;
        self.objects.push(RuntimeObject {name:String::from(name),object,refs:1,handle});
        Ok(handle)
    }

    pub fn symbol(&self, handle: u64, name: &str) -> Result<u64, &'static str> {
        let o=&self.objects.iter().find(|o|o.handle==handle && o.refs>0).ok_or("invalid handle")?.object;
        let mut weak=None;
        for i in 1..o.count()? {
            let (n,info,vis,sec,val)=o.symbol(i)?;
            if n!=name || sec==0 || sec>=0xff00 || !matches!(info&15,0|1|2) ||
                !matches!(vis&3,0|3) || o.version_index(i)?&0x8000!=0 {continue}
            match info>>4 {
                1 => return o.address(val),
                2 => weak=Some(o.address(val)?),
                _ => {}
            }
        }
        weak.ok_or("symbol absent")
    }

    pub fn close(&mut self, handle: u64) -> Result<(), &'static str> {
        let o=self.objects.iter_mut().find(|o|o.handle==handle && o.refs>0).ok_or("invalid handle")?;
        o.refs-=1;
        Ok(())
    }
}
