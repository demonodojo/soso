//! Staged extraction of one verified OCI layer. The staging tree is never
//! mounted or published as an image. Links, whiteouts and all ownership/mode
//! metadata remain logical records for the later layer-application step.
use super::*;
use core_::{oci_layer::{self,Encoding}, oci_tar::{Entry,Kind,Parser,TarSink}};

const STAGES: &str = "/var/imagenes/.tar-stage";
// Legacy VFS backends may buffer a complete open file. Limit that buffer
// until positioned writes to native SosoFS are available everywhere.
const MAX_FILE: u64 = 8 * 1024 * 1024;
const WRITE_BUFFER: usize = 64 * 1024;
const MAX_RECORD_BYTES: usize = 24 * 1024 * 1024;

fn checked_dir(path: &str) -> Result<(),String> {
    let mut st=abi::Stat::default();
    if sys::lstat(path,&mut st) < 0 {
        if sys::mkdir(path) < 0 && sys::lstat(path,&mut st) < 0 {
            return Err("cannot create TAR staging directory".into());
        }
    }
    if sys::lstat(path,&mut st) < 0 || st.file_type != abi::FT_DIR {
        return Err("TAR staging parent is not a directory".into());
    }
    Ok(())
}

pub struct StagedLayer {
    dir: String,
    pub records: Vec<Entry>,
    pub expanded_size: u64,
}
impl StagedLayer {
    pub fn root(&self) -> String { format!("{}/rootfs",self.dir) }
}
impl Drop for StagedLayer {
    fn drop(&mut self) { borrar_arbol(&self.dir); }
}

struct Extractor<'a> {
    root: String,
    records: &'a mut Vec<Entry>,
    record_bytes: usize,
    fd: Option<u64>,
    expected: u64,
    written: u64,
    pending: Vec<u8>,
}
impl Extractor<'_> {
    fn new<'a>(root:String,records:&'a mut Vec<Entry>)->Extractor<'a>{
        Extractor {root,records,record_bytes:0,fd:None,expected:0,written:0,
            pending:Vec::with_capacity(WRITE_BUFFER)}
    }
    fn parents(&self,path:&str)->Result<String,String>{
        let mut current=self.root.clone();
        checked_dir(&current)?;
        if let Some((parent,_))=path.rsplit_once('/') {
            for part in parent.split('/') {
                current.push('/');
                current.push_str(part);
                checked_dir(&current)?;
            }
        }
        Ok(if path.is_empty(){self.root.clone()}else{format!("{}/{path}",self.root)})
    }
    fn flush(&mut self)->Result<(),String>{
        if self.pending.is_empty(){return Ok(());}
        let fd=self.fd.ok_or("TAR data without open file")?;
        sys::write_all(fd,&self.pending).map_err(|_|"TAR staged write failed")?;
        self.pending.clear();
        Ok(())
    }
}
impl TarSink for Extractor<'_> {
    fn begin(&mut self,e:&Entry)->Result<(),String>{
        if self.fd.is_some(){return Err("TAR entry already open".into());}
        let target_bytes=match &e.kind {
            Kind::Symlink(t)|Kind::Hardlink(t)|Kind::Whiteout(t)|Kind::OpaqueDirectory(t)=>t.len(),
            _=>0,
        };
        let attr_bytes=e.mtime.len()+[&e.atime,&e.ctime,&e.uname,&e.gname]
            .iter().map(|v|v.as_ref().map_or(0,|s|s.len())).sum::<usize>();
        self.record_bytes=self.record_bytes.checked_add(e.path.len()+target_bytes+attr_bytes+core::mem::size_of::<Entry>())
            .ok_or("TAR metadata overflow")?;
        if self.record_bytes>MAX_RECORD_BYTES{return Err("TAR metadata exceeds staging budget".into());}
        self.expected=e.size;
        self.written=0;
        match &e.kind {
            Kind::Directory=>{let path=self.parents(&e.path)?;checked_dir(&path)?;fijar_modo_dir(&path,e.mode)?;}
            Kind::File=>{
                if e.size>MAX_FILE{return Err("TAR file exceeds legacy VFS staging limit".into());}
                let path=self.parents(&e.path)?;
                let mut st=abi::Stat::default();
                if sys::lstat(&path,&mut st)>=0{return Err("TAR staged file already exists".into());}
                let fd=sys::open(&path,abi::O_WRONLY|abi::O_CREAT|abi::O_EXCL);
                if fd<0{return Err("cannot exclusively create TAR staged file".into());}
                self.fd=Some(fd as u64);
            }
            // Never create a live symlink, hard link or deletion marker here.
            // Applying these records requires the lower-layer tree and a
            // separate no-follow path traversal policy.
            Kind::Symlink(_)|Kind::Hardlink(_)|Kind::Whiteout(_)|Kind::OpaqueDirectory(_)=>{}
        }
        self.records.push(e.clone());
        Ok(())
    }
    fn data(&mut self,mut bytes:&[u8])->Result<(),String>{
        if self.fd.is_none(){return Err("TAR payload without file".into());}
        self.written=self.written.checked_add(bytes.len() as u64).ok_or("TAR file size overflow")?;
        if self.written>self.expected{return Err("excess TAR file data".into());}
        while !bytes.is_empty(){
            let n=(WRITE_BUFFER-self.pending.len()).min(bytes.len());
            self.pending.extend_from_slice(&bytes[..n]);bytes=&bytes[n..];
            if self.pending.len()==WRITE_BUFFER{self.flush()?;}
        }
        Ok(())
    }
    fn end(&mut self)->Result<(),String>{
        if self.expected!=self.written{return Err("incomplete TAR staged file".into());}
        self.flush()?;
        if let Some(fd)=self.fd.take(){
            if sys::close(fd)<0{return Err("cannot commit staged TAR file".into());}
            let e=self.records.last().ok_or("missing TAR entry")?;
            let mut st=abi::Stat::default();
            let path=format!("{}/{}",self.root,e.path);
            if sys::lstat(&path,&mut st)<0||st.file_type!=abi::FT_FILE||st.size!=e.size{
                return Err("staged TAR file size mismatch".into());
            }
            // The mode follows the inode through the later renames and links.
            fijar_modo(&path,e.mode)?;
        }
        Ok(())
    }
}
impl Drop for Extractor<'_>{
    fn drop(&mut self){if let Some(fd)=self.fd.take(){let _=sys::close(fd);}}
}

/// Read the cached compressed bytes, verify both hashes, parse TAR and stage
/// regular files. Any failure removes the entire private tree. The returned
/// object is deliberately ephemeral and owns cleanup.
pub fn extract(digest:&str,size:u64,diff_id:&str,encoding:Encoding,limit:u64)->Result<StagedLayer,String>{
    if !core_::oci_manifest::valid_digest(digest)||!core_::oci_manifest::valid_digest(diff_id)
        ||size>super::blob_cache::MAX_BLOB||limit>oci_layer::MAX_EXPANDED{
        return Err("invalid TAR layer descriptor".into());
    }
    checked_dir(core_::DIR_IMAGENES)?;
    checked_dir(STAGES)?;
    let dir=format!("{STAGES}/{}",sys::getpid());
    if sys::mkdir(&dir)<0{return Err("cannot claim private TAR staging directory".into());}
    let mut stage=StagedLayer{dir,records:Vec::new(),expanded_size:0};
    let root=stage.root();
    checked_dir(&root)?;
    let expanded={
        let mut sink=Extractor::new(root,&mut stage.records);
        let mut parser=Parser::new();
        let bytes=super::blob_cache::with_reader(digest,size,|reader|{
            oci_layer::decode(encoding,size,digest,diff_id,limit,
                |buf|reader.read(buf),|chunk|parser.feed(chunk,&mut sink))
        })?;
        parser.finish()?;
        bytes
    };
    stage.expanded_size=expanded;
    Ok(stage)
}

/// Diagnostic: verifies extraction, reports metadata counts and destroys the
/// staging tree. It is not docker load, pull, or an installed image.
pub fn command(args:&[&str])->Result<u8,String>{
    let [digest,size,diff_id,encoding]=args else {
        return Err("uso: socker image check-layer SHA256 SIZE DIFF_ID tar|gzip".into());
    };
    let size=size.parse::<u64>().map_err(|_|"invalid layer size")?;
    let encoding=match *encoding{"tar"=>Encoding::Tar,"gzip"=>Encoding::Gzip,
        _=>return Err("invalid layer encoding".into())};
    let stage=extract(digest,size,diff_id,encoding,oci_layer::MAX_EXPANDED)?;
    let files=stage.records.iter().filter(|e|matches!(&e.kind,Kind::File)).count();
    let dirs=stage.records.iter().filter(|e|matches!(&e.kind,Kind::Directory)).count();
    let links=stage.records.iter().filter(|e|matches!(&e.kind,Kind::Symlink(_)|Kind::Hardlink(_))).count();
    let whiteouts=stage.records.iter().filter(|e|matches!(&e.kind,Kind::Whiteout(_)|Kind::OpaqueDirectory(_))).count();
    println!("TAR verified files={files} directories={dirs} links={links} whiteouts={whiteouts} bytes={}",stage.expanded_size);
    Ok(0)
}
