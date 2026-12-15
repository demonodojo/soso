//! Strict streaming USTAR parser for OCI layers. No filesystem operations.
//! The sink must stage output and never follow archive-provided symlinks.
//! Whiteouts are events, not files: apply them only to lower layers.
use alloc::{collections::BTreeMap, format, string::{String, ToString}, vec::Vec};

const BLOCK: usize = 512;
pub const MAX_ENTRIES: usize = 100_000;
pub const MAX_COMPONENTS: usize = 1_000_000;
pub const MAX_PATH_BYTES: usize = 4096;
const MAX_PATH_STORAGE: usize = 16 * 1024 * 1024;
const MAX_DEPTH: usize = 64;
const MAX_LINKS: usize = 16_384;
const MAX_FILE: u64 = crate::oci_layer::MAX_EXPANDED;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Kind {
    File,
    Directory,
    Symlink(String),
    Hardlink(String),
    Whiteout(String),
    OpaqueDirectory(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    /// Normalized path relative to the image root. Empty denotes root.
    pub path: String,
    pub kind: Kind,
    pub size: u64,
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
}

pub trait TarSink {
    fn begin(&mut self, entry: &Entry) -> Result<(), String>;
    fn data(&mut self, bytes: &[u8]) -> Result<(), String>;
    fn end(&mut self) -> Result<(), String>;
}

fn field(bytes: &[u8]) -> Result<&str, String> {
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    if bytes[end..].iter().any(|&b| b != 0) {
        return Err("nonzero bytes after TAR field terminator".into());
    }
    core::str::from_utf8(&bytes[..end]).map_err(|_| "non-UTF8 TAR field".into())
}

fn octal(bytes: &[u8]) -> Result<u64, String> {
    let start = bytes.iter().position(|&b| b != b' ').unwrap_or(bytes.len());
    let bytes = &bytes[start..];
    let end = bytes.iter().position(|&b| b == 0 || b == b' ').unwrap_or(bytes.len());
    if end == 0 || bytes[end..].iter().any(|&b| b != 0 && b != b' ') {
        return Err("invalid TAR octal field".into());
    }
    let mut value = 0u64;
    for &b in &bytes[..end] {
        if !(b'0'..=b'7').contains(&b) { return Err("unsupported TAR numeric encoding".into()); }
        value = value.checked_mul(8).and_then(|v| v.checked_add((b-b'0') as u64))
            .ok_or("TAR numeric overflow")?;
    }
    Ok(value)
}

fn component_ok(s: &str) -> bool {
    !s.is_empty() && s.len() <= 255 && s != "." && s != ".."
        && s != ".socker-ocultos" && !s.contains('\\')
        && !s.bytes().any(|b| b < 32 || b == 127)
}

pub fn normalize(path: &str) -> Result<String, String> {
    if path.is_empty() || path.starts_with('/') || path.len() > MAX_PATH_BYTES {
        return Err("unsafe TAR path".into());
    }
    let mut parts = Vec::new();
    for part in path.split('/') {
        if part.is_empty() || part == "." { continue; }
        if !component_ok(part) || parts.len() >= MAX_DEPTH
            || parts.last().is_some_and(|p: &&str| p.starts_with(".wh.")) {
            return Err("unsafe TAR path component".into());
        }
        parts.push(part);
    }
    if parts.first() == Some(&"models") { return Err("/models is reserved".into()); }
    Ok(parts.join("/"))
}

fn validate_symlink(path: &str, target: &str) -> Result<(), String> {
    if target.is_empty() || target.len() > MAX_PATH_BYTES {
        return Err("invalid symbolic link target".into());
    }
    // Absolute links are relative to the eventual container root, not the
    // host root. Reject lexical escapes, hidden metadata and /models.
    let mut components: Vec<&str> = if target.starts_with('/') { Vec::new() }
        else { path.rsplit_once('/').map(|(p,_)| p.split('/').collect()).unwrap_or_default() };
    for part in target.split('/') {
        match part {
            "" | "." => (),
            ".." => { components.pop().ok_or("symbolic link escapes image root")?; }
            _ => {
                if !component_ok(part) || part.starts_with(".wh.") || components.len() >= MAX_DEPTH {
                    return Err("unsafe symbolic link component".into());
                }
                components.push(part);
            }
        }
    }
    if components.first() == Some(&"models") { return Err("symbolic link targets reserved path".into()); }
    Ok(())
}

fn parse_header(h: &[u8; BLOCK]) -> Result<Entry, String> {
    let checksum = octal(&h[148..156])?;
    let actual: u64 = h.iter().enumerate().map(|(i,&b)| if (148..156).contains(&i) { 32 } else { b as u64 }).sum();
    if checksum != actual { return Err("TAR header checksum mismatch".into()); }
    if &h[257..263] != b"ustar\0" || &h[263..265] != b"00" {
        return Err("unsupported TAR format (USTAR required)".into());
    }
    let name = field(&h[..100])?;
    let prefix = field(&h[345..500])?;
    let path = normalize(&if prefix.is_empty() { name.to_string() } else { format!("{prefix}/{name}") })?;
    let size = octal(&h[124..136])?;
    let mode = u32::try_from(octal(&h[100..108])?).map_err(|_| "invalid TAR mode")?;
    let uid = u32::try_from(octal(&h[108..116])?).map_err(|_| "invalid TAR uid")?;
    let gid = u32::try_from(octal(&h[116..124])?).map_err(|_| "invalid TAR gid")?;
    if mode > 0o7777 || size > MAX_FILE { return Err("invalid TAR file mode or size".into()); }
    let link = field(&h[157..257])?;
    let kind = match h[156] {
        0 | b'0' => {
            if !link.is_empty() { return Err("unexpected TAR link name".into()); }
            Kind::File
        }
        b'5' if link.is_empty() => Kind::Directory,
        b'2' => {
            validate_symlink(&path, link)?;
            Kind::Symlink(link.into())
        }
        b'1' => {
            let target = normalize(link)?;
            if target.is_empty() || target.split('/').any(|p| p.starts_with(".wh."))
                || target == path || target.starts_with(&format!("{path}/"))
                || path.starts_with(&format!("{target}/")) {
                return Err("invalid hard link target".into());
            }
            Kind::Hardlink(target)
        }
        _ => return Err("unsupported TAR entry type (special files and extensions rejected)".into()),
    };
    if path.is_empty() && !matches!(&kind, Kind::Directory) {
        return Err("non-directory TAR root entry".into());
    }
    if !matches!(&kind, Kind::File) && size != 0 {
        return Err("non-file TAR entry has payload".into());
    }
    let (parent, base) = path.rsplit_once('/').unwrap_or(("", path.as_str()));
    let kind = if base.starts_with(".wh.") {
        if !matches!(&kind, Kind::File) || size != 0 {
            return Err("invalid OCI whiteout".into());
        }
        if base == ".wh..wh..opq" {
            Kind::OpaqueDirectory(parent.into())
        } else {
            let target = &base[4..];
            if !component_ok(target) || target.starts_with(".wh.") {
                return Err("invalid OCI whiteout target".into());
            }
            let target = if parent.is_empty() { target.into() } else { format!("{parent}/{target}") };
            if target == "models" { return Err("whiteout targets reserved path".into()); }
            Kind::Whiteout(target)
        }
    } else { kind };
    Ok(Entry { path, kind, size, mode, uid, gid })
}

/// Incremental parser. Memory depends on bounded path metadata plus one
/// 512-byte block, not file payload size. A parser is single-use; discard
/// the entire staged output after any error.
pub struct Parser {
    block: [u8;BLOCK],
    used: usize,
    remaining: u64,
    zero_blocks: u8,
    entries: usize,
    components: usize,
    path_bytes: usize,
    links: usize,
    payload: u64,
    seen: BTreeMap<String,bool>,
}

impl Parser {
    pub fn new() -> Self {
        Self { block: [0;BLOCK], used: 0, remaining: 0, zero_blocks: 0, entries: 0,
            components: 0, path_bytes: 0, links: 0, payload: 0, seen: BTreeMap::new() }
    }

    fn register(&mut self, e: &Entry) -> Result<(), String> {
        self.entries += 1;
        self.components += e.path.split('/').count();
        self.path_bytes += e.path.len();
        self.payload = self.payload.checked_add(e.size).ok_or("TAR payload overflow")?;
        if matches!(&e.kind, Kind::Symlink(_) | Kind::Hardlink(_)) { self.links += 1; }
        if self.entries > MAX_ENTRIES || self.components > MAX_COMPONENTS
            || self.path_bytes > MAX_PATH_STORAGE || self.links > MAX_LINKS
            || self.payload > MAX_FILE {
            return Err("TAR layer budget exceeded".into());
        }
        if self.seen.contains_key(&e.path) { return Err("duplicate TAR path".into()); }
        // Reject non-directory ancestors regardless of archive order. Never
        // ask a sink to resolve a path through an archive-created symlink.
        for (i, _) in e.path.match_indices('/') {
            if self.seen.get(&e.path[..i]) == Some(&false) {
                return Err("TAR path traverses non-directory".into());
            }
        }
        let directory = matches!(&e.kind, Kind::Directory);
        if !directory {
            let prefix = format!("{}/", e.path);
            if self.seen.range(prefix.clone()..).next().is_some_and(|(k,_)| k.starts_with(&prefix)) {
                return Err("non-directory TAR entry has descendants".into());
            }
        }
        self.seen.insert(e.path.clone(), directory);
        Ok(())
    }

    fn process<S: TarSink>(&mut self, sink: &mut S) -> Result<(), String> {
        if self.remaining > 0 {
            let n = self.remaining.min(BLOCK as u64) as usize;
            sink.data(&self.block[..n])?;
            self.remaining -= n as u64;
            if self.remaining == 0 {
                if self.block[n..].iter().any(|&b| b != 0) {
                    return Err("nonzero TAR payload padding".into());
                }
                sink.end()?;
            }
            return Ok(());
        }
        if self.block.iter().all(|&b| b == 0) {
            self.zero_blocks = self.zero_blocks.saturating_add(1);
            return Ok(());
        }
        if self.zero_blocks != 0 { return Err("nonzero data after TAR end marker".into()); }
        let e = parse_header(&self.block)?;
        self.register(&e)?;
        sink.begin(&e)?;
        self.remaining = e.size;
        if self.remaining == 0 { sink.end()?; }
        Ok(())
    }

    pub fn feed<S: TarSink>(&mut self, mut bytes: &[u8], sink: &mut S) -> Result<(), String> {
        while !bytes.is_empty() {
            let n = (BLOCK-self.used).min(bytes.len());
            self.block[self.used..self.used+n].copy_from_slice(&bytes[..n]);
            self.used += n;
            bytes = &bytes[n..];
            if self.used == BLOCK {
                self.process(sink)?;
                self.used = 0;
            }
        }
        Ok(())
    }

    pub fn finish(self) -> Result<(), String> {
        if self.used != 0 || self.remaining != 0 || self.zero_blocks < 2 {
            return Err("truncated TAR archive or missing end marker".into());
        }
        Ok(())
    }
}

impl Default for Parser { fn default() -> Self { Self::new() } }

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    fn num(dst: &mut [u8], n: u64) {
        let s = format!("{:0width$o}", n, width=dst.len()-1);
        let len=dst.len();
        dst[..len-1].copy_from_slice(s.as_bytes());
        dst[len-1]=0;
    }
    fn header(path: &str, kind: u8, link: &str, size: u64) -> [u8;BLOCK] {
        let mut h=[0;BLOCK];
        h[..path.len()].copy_from_slice(path.as_bytes());
        h[157..157+link.len()].copy_from_slice(link.as_bytes());
        num(&mut h[100..108],0o755);
        num(&mut h[108..116],1000);
        num(&mut h[116..124],1000);
        num(&mut h[124..136],size);
        num(&mut h[136..148],0);
        h[156]=kind;
        h[257..263].copy_from_slice(b"ustar\0");
        h[263..265].copy_from_slice(b"00");
        h[148..156].fill(b' ');
        let sum=h.iter().map(|&b| b as u64).sum();
        num(&mut h[148..156],sum);
        h
    }
    fn append(a:&mut Vec<u8>, path:&str, kind:u8, link:&str, bytes:&[u8]) {
        a.extend_from_slice(&header(path,kind,link,bytes.len() as u64));
        a.extend_from_slice(bytes);
        a.resize((a.len()+BLOCK-1)/BLOCK*BLOCK,0);
    }
    #[derive(Default)]
    struct Sink { entries:Vec<Entry>, payload:Vec<u8>, ended:usize }
    impl TarSink for Sink {
        fn begin(&mut self,e:&Entry)->Result<(),String>{self.entries.push(e.clone());Ok(())}
        fn data(&mut self,b:&[u8])->Result<(),String>{self.payload.extend_from_slice(b);Ok(())}
        fn end(&mut self)->Result<(),String>{self.ended+=1;Ok(())}
    }
    fn parse(a:&[u8])->Result<Sink,String>{
        let mut p=Parser::new();let mut s=Sink::default();
        for b in a.chunks(37){p.feed(b,&mut s)?;}
        p.finish()?;Ok(s)
    }
    fn finish(a:&mut Vec<u8>){a.extend_from_slice(&[0;2*BLOCK]);}
    #[test]
    fn streams_files_links_permissions_and_whiteouts(){
        let mut a=Vec::new();
        append(&mut a,"./bin/",b'5',"",b"");
        append(&mut a,"bin/app",b'0',"",&vec![42;777]);
        append(&mut a,"bin/sh",b'2',"app",b"");
        append(&mut a,"bin/copy",b'1',"bin/app",b"");
        append(&mut a,"bin/.wh.old",b'0',"",b"");
        append(&mut a,"etc/.wh..wh..opq",b'0',"",b"");
        finish(&mut a);
        let s=parse(&a).unwrap();
        assert_eq!(s.entries.len(),6);
        assert_eq!(s.ended,6);
        assert_eq!(s.payload,vec![42;777]);
        assert_eq!(s.entries[1].mode,0o755);
        assert_eq!(s.entries[1].uid,1000);
        assert_eq!(s.entries[2].kind,Kind::Symlink("app".into()));
        assert_eq!(s.entries[3].kind,Kind::Hardlink("bin/app".into()));
        assert_eq!(s.entries[4].kind,Kind::Whiteout("bin/old".into()));
        assert_eq!(s.entries[5].kind,Kind::OpaqueDirectory("etc".into()));
    }
    #[test]
    fn rejects_escape_duplicates_special_types_and_link_parents(){
        for (p,k,l) in [("../escape",b'0',""),("/etc",b'0',""),("x/../y",b'0',""),
            ("models/x",b'0',""),("a/.socker-ocultos/x",b'0',""),
            ("x",b'3',""),("x",b'6',""),("x",b'x',""),
            ("x",b'2',"../escape"),("x",b'1',"../escape"),
            ("x",b'1',"x"),(".wh.models",b'0',""),(".wh...",b'0',""),
            (".wh.file",b'5',""),("a/.wh.x/child",b'0',"")] {
            let mut a=Vec::new();append(&mut a,p,k,l,b"");finish(&mut a);
            assert!(parse(&a).is_err(),"{p} {k} {l}");
        }
        for order in [false,true] {
            let mut a=Vec::new();
            if order{append(&mut a,"dir/file",b'0',"",b"");}
            append(&mut a,"dir",b'2',"target",b"");
            if !order{append(&mut a,"dir/file",b'0',"",b"");}
            finish(&mut a);assert!(parse(&a).is_err());
        }
        let mut a=Vec::new();
        append(&mut a,"./x",b'0',"",b"");append(&mut a,"x",b'0',"",b"");
        finish(&mut a);assert!(parse(&a).is_err());
    }
    #[test]
    fn rejects_corruption_truncation_and_trailing_content(){
        let mut a=Vec::new();append(&mut a,"x",b'0',"",b"hello");finish(&mut a);
        assert!(parse(&a[..a.len()-BLOCK]).is_err());
        assert!(parse(&a[..BLOCK+2]).is_err());
        let mut b=a.clone();b[0]^=1;assert!(parse(&b).is_err());
        let mut b=a.clone();b[BLOCK+5]=1;assert!(parse(&b).is_err());
        a.extend_from_slice(&header("hidden",b'0',"",0));assert!(parse(&a).is_err());
    }
}
