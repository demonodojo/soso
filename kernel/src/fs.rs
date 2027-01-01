//! Montaje de sosofs (virtio-blk 0 o NVMe 0) y sosomfs (NVMe 1 / NVMe 0 / virtio-blk 1).

use crate::drivers::blkstat;
use crate::{klogln, println};
use block_dev::{Block, BlockDevice, BlockError, BLOCK_SIZE};
use sosofs::{CachedBlockDevice, Sosofs};
use sosomfs::Sosomfs;
use spin::{Mutex, Once};

#[cfg(feature = "drv-virtio-blk")]
pub struct VirtioDev0;
#[cfg(feature = "drv-virtio-blk")]
pub struct VirtioDev1;

const SECTORS_PER_BLOCK: u64 = (BLOCK_SIZE / 512) as u64;

#[cfg(feature = "drv-virtio-blk")]
impl BlockDevice for VirtioDev0 {
    fn block_count(&self) -> u64 {
        crate::drivers::virtio_blk::capacity_sectors().unwrap_or(0) / SECTORS_PER_BLOCK
    }

    fn read_block(&mut self, block: u64, buf: &mut Block) -> Result<(), BlockError> {
        crate::drivers::virtio_blk::read_blocks_slot(0, block * SECTORS_PER_BLOCK, buf)
            .map_err(|_| BlockError::Io)
    }

    fn write_block(&mut self, block: u64, buf: &Block) -> Result<(), BlockError> {
        crate::drivers::virtio_blk::write_blocks_slot(0, block * SECTORS_PER_BLOCK, buf)
            .map_err(|_| BlockError::Io)
    }

    fn flush(&mut self) -> Result<(), BlockError> {
        crate::drivers::virtio_blk::flush_slot(0).map_err(|_| BlockError::Io)
    }

    fn max_blocks_per_request(&self) -> usize {
        sosomfs::MAX_REQ_BLOCKS
    }

    fn read_blocks(&mut self, start: u64, buf: &mut [u8]) -> Result<(), BlockError> {
        crate::drivers::virtio_blk::read_blocks_slot(0, start * SECTORS_PER_BLOCK, buf)
            .map_err(|_| BlockError::Io)
    }
}

#[cfg(feature = "drv-virtio-blk")]
impl BlockDevice for VirtioDev1 {
    fn block_count(&self) -> u64 {
        crate::drivers::virtio_blk::capacity_sectors1().unwrap_or(0) / SECTORS_PER_BLOCK
    }

    fn read_block(&mut self, block: u64, buf: &mut Block) -> Result<(), BlockError> {
        crate::drivers::virtio_blk::read_blocks_slot(1, block * SECTORS_PER_BLOCK, buf)
            .map_err(|_| BlockError::Io)
    }

    fn write_block(&mut self, block: u64, buf: &Block) -> Result<(), BlockError> {
        crate::drivers::virtio_blk::write_blocks_slot(1, block * SECTORS_PER_BLOCK, buf)
            .map_err(|_| BlockError::Io)
    }

    fn flush(&mut self) -> Result<(), BlockError> {
        crate::drivers::virtio_blk::flush_slot(1).map_err(|_| BlockError::Io)
    }

    fn max_blocks_per_request(&self) -> usize {
        sosomfs::MAX_REQ_BLOCKS
    }

    fn read_blocks(&mut self, start: u64, buf: &mut [u8]) -> Result<(), BlockError> {
        crate::drivers::virtio_blk::read_blocks_slot(1, start * SECTORS_PER_BLOCK, buf)
            .map_err(|_| BlockError::Io)
    }
}

fn cache_blocks_modelos() -> usize {
    let libres = crate::mm::FRAME_ALLOC
        .get()
        .map(|a| a.lock().free_frames())
        .unwrap_or(0);
    (libres / 32).clamp(64, 2048)
}

fn grow_root_if_needed(fs: &mut Fs, part_blocks: u64) {
    if part_blocks <= fs.block_count() {
        return;
    }
    match fs.grow_to(part_blocks) {
        Ok(()) => klogln!(
            "fs: sosofs grow → {} bloques (partición {})",
            fs.block_count(),
            part_blocks
        ),
        Err(e) => println!("fs: sosofs grow falló ({e:?})"),
    }
}

fn grow_models_if_needed(mfs: &mut ModelsFs, part_blocks: u64) {
    if part_blocks <= mfs.total_blocks() {
        return;
    }
    let mut sb = *mfs.superblock();
    sosomfs::import::grow_superblock(&mut sb, part_blocks);
    if sosomfs::import::commit_grow(mfs.cache.volume_mut().inner_mut(), &sb).is_err() {
        println!("fs: sosomfs grow falló");
        return;
    }
    if mfs.reload_from_disk().is_err() {
        println!("fs: sosomfs reload tras grow falló");
        return;
    }
    klogln!(
        "fs: sosomfs grow → {} bloques (partición {})",
        mfs.total_blocks(),
        part_blocks
    );
}

/// Backend del rootfs: virtio-blk 0, NVMe 0, o partición GPT live.
pub enum RootDev {
    #[cfg(feature = "drv-virtio-blk")]
    Virtio(VirtioDev0),
    #[cfg(feature = "drv-nvme")]
    Nvme,
    #[cfg(feature = "drv-live-disk")]
    Live(crate::drivers::live_disk::LiveRootDev),
}

impl BlockDevice for RootDev {
    fn block_count(&self) -> u64 {
        match self {
            #[cfg(feature = "drv-virtio-blk")]
            RootDev::Virtio(v) => v.block_count(),
            #[cfg(feature = "drv-nvme")]
            RootDev::Nvme => crate::drivers::nvme::block_count_4k_slot(0).unwrap_or(0),
            #[cfg(feature = "drv-live-disk")]
            RootDev::Live(l) => l.block_count(),
        }
    }

    fn read_block(&mut self, block: u64, buf: &mut Block) -> Result<(), BlockError> {
        let t = blkstat::Peticion::empieza();
        let r = match self {
            #[cfg(feature = "drv-virtio-blk")]
            RootDev::Virtio(v) => v.read_block(block, buf),
            #[cfg(feature = "drv-nvme")]
            RootDev::Nvme => crate::drivers::nvme::read_block4k_slot(0, block, buf)
                .map_err(|_| BlockError::Io),
            #[cfg(feature = "drv-live-disk")]
            RootDev::Live(l) => l.read_block(block, buf),
        };
        t.termina(1);
        r
    }

    fn write_block(&mut self, block: u64, buf: &Block) -> Result<(), BlockError> {
        blkstat::escritura(1);
        match self {
            #[cfg(feature = "drv-virtio-blk")]
            RootDev::Virtio(v) => v.write_block(block, buf),
            #[cfg(feature = "drv-nvme")]
            RootDev::Nvme => crate::drivers::nvme::write_block4k_slot(0, block, buf)
                .map_err(|_| BlockError::Io),
            #[cfg(feature = "drv-live-disk")]
            RootDev::Live(l) => l.write_block(block, buf),
        }
    }

    fn flush(&mut self) -> Result<(), BlockError> {
        match self {
            #[cfg(feature = "drv-virtio-blk")]
            RootDev::Virtio(v) => v.flush(),
            #[cfg(feature = "drv-nvme")]
            RootDev::Nvme => crate::drivers::nvme::flush_slot(0).map_err(|_| BlockError::Io),
            #[cfg(feature = "drv-live-disk")]
            RootDev::Live(l) => l.flush(),
        }
    }

    fn max_blocks_per_request(&self) -> usize {
        match self {
            #[cfg(feature = "drv-virtio-blk")]
            RootDev::Virtio(v) => v.max_blocks_per_request(),
            #[cfg(feature = "drv-nvme")]
            RootDev::Nvme => crate::drivers::nvme::max_blocks4k_slot(0)
                .min(sosomfs::MAX_REQ_BLOCKS),
            #[cfg(feature = "drv-live-disk")]
            RootDev::Live(l) => l.max_blocks_per_request(),
        }
    }

    fn read_blocks(&mut self, start: u64, buf: &mut [u8]) -> Result<(), BlockError> {
        let bloques = (buf.len() / block_dev::BLOCK_SIZE) as u64;
        let t = blkstat::Peticion::empieza();
        let r = match self {
            #[cfg(feature = "drv-virtio-blk")]
            RootDev::Virtio(v) => v.read_blocks(start, buf),
            #[cfg(feature = "drv-nvme")]
            RootDev::Nvme => crate::drivers::nvme::read_blocks4k_slot(0, start, buf)
                .map_err(|_| BlockError::Io),
            #[cfg(feature = "drv-live-disk")]
            RootDev::Live(l) => l.read_blocks(start, buf),
        };
        t.termina(bloques);
        r
    }
}

/// Backend del disco de modelos: NVMe (slot 1 preferido) o virtio-blk 1.
pub enum ModelsDev {
    #[cfg(feature = "drv-nvme")]
    Nvme(usize),
    #[cfg(feature = "drv-virtio-blk")]
    Virtio(VirtioDev1),
    #[cfg(feature = "drv-live-disk")]
    Live(crate::drivers::live_disk::LiveModelsDev),
}

impl BlockDevice for ModelsDev {
    fn block_count(&self) -> u64 {
        match self {
            #[cfg(feature = "drv-nvme")]
            ModelsDev::Nvme(slot) => {
                crate::drivers::nvme::block_count_4k_slot(*slot).unwrap_or(0)
            }
            #[cfg(feature = "drv-virtio-blk")]
            ModelsDev::Virtio(v) => v.block_count(),
            #[cfg(feature = "drv-live-disk")]
            ModelsDev::Live(l) => l.block_count(),
        }
    }

    fn read_block(&mut self, block: u64, buf: &mut Block) -> Result<(), BlockError> {
        let t = blkstat::Peticion::empieza();
        let r = match self {
            #[cfg(feature = "drv-nvme")]
            ModelsDev::Nvme(slot) => crate::drivers::nvme::read_block4k_slot(*slot, block, buf)
                .map_err(|_| BlockError::Io),
            #[cfg(feature = "drv-virtio-blk")]
            ModelsDev::Virtio(v) => v.read_block(block, buf),
            #[cfg(feature = "drv-live-disk")]
            ModelsDev::Live(l) => l.read_block(block, buf),
        };
        t.termina(1);
        r
    }

    fn write_block(&mut self, block: u64, buf: &Block) -> Result<(), BlockError> {
        blkstat::escritura(1);
        match self {
            #[cfg(feature = "drv-nvme")]
            ModelsDev::Nvme(slot) => crate::drivers::nvme::write_block4k_slot(*slot, block, buf)
                .map_err(|_| BlockError::Io),
            #[cfg(feature = "drv-virtio-blk")]
            ModelsDev::Virtio(v) => v.write_block(block, buf),
            #[cfg(feature = "drv-live-disk")]
            ModelsDev::Live(l) => l.write_block(block, buf),
        }
    }

    fn flush(&mut self) -> Result<(), BlockError> {
        match self {
            #[cfg(feature = "drv-nvme")]
            ModelsDev::Nvme(slot) => crate::drivers::nvme::flush_slot(*slot).map_err(|_| BlockError::Io),
            #[cfg(feature = "drv-virtio-blk")]
            ModelsDev::Virtio(v) => v.flush(),
            #[cfg(feature = "drv-live-disk")]
            ModelsDev::Live(l) => l.flush(),
        }
    }

    fn max_blocks_per_request(&self) -> usize {
        match self {
            #[cfg(feature = "drv-nvme")]
            ModelsDev::Nvme(slot) => crate::drivers::nvme::max_blocks4k_slot(*slot)
                .min(sosomfs::MAX_REQ_BLOCKS),
            #[cfg(feature = "drv-virtio-blk")]
            ModelsDev::Virtio(v) => v.max_blocks_per_request(),
            #[cfg(feature = "drv-live-disk")]
            ModelsDev::Live(l) => l.max_blocks_per_request(),
        }
    }

    fn read_blocks(&mut self, start: u64, buf: &mut [u8]) -> Result<(), BlockError> {
        let bloques = (buf.len() / block_dev::BLOCK_SIZE) as u64;
        let t = blkstat::Peticion::empieza();
        let r = match self {
            #[cfg(feature = "drv-nvme")]
            ModelsDev::Nvme(slot) => crate::drivers::nvme::read_blocks4k_slot(*slot, start, buf)
                .map_err(|_| BlockError::Io),
            #[cfg(feature = "drv-virtio-blk")]
            ModelsDev::Virtio(v) => v.read_blocks(start, buf),
            #[cfg(feature = "drv-live-disk")]
            ModelsDev::Live(l) => l.read_blocks(start, buf),
        };
        t.termina(bloques);
        r
    }
}

pub type Fs = Sosofs<CachedBlockDevice<RootDev>>;
pub type ModelsFs = Sosomfs<sosomfs::SingleDev<ModelsDev>>;

pub static FS: Once<crate::arch::percpu::TrackedMutex<Fs>> = Once::new();
pub static MODELS: Once<Mutex<ModelsFs>> = Once::new();

// No legacy VFS or importer receives this volume. Descriptor routing for
// candidate model consumers will use a separate authorized read-only API.
#[cfg(feature="v12-installed-root")]
type CandidateModelsFs=Sosomfs<sosomfs::SingleDev<crate::drivers::live_disk::CandidateModelsDev>>;
#[cfg(feature="v12-installed-root")]
#[derive(Clone)]
struct CandidateModelNode {
    path:alloc::string::String,
    parent:usize,
    children:alloc::vec::Vec<usize>,
    shard:Option<(usize,usize)>,
    /// Deleted. Its number is not used again until the next boot, so whoever
    /// still holds it gets ENOENT and never another model's data.
    gone:bool,
}
#[cfg(feature="v12-installed-root")]
#[derive(Clone)]
struct CandidateModelTree {
    nodes:alloc::vec::Vec<CandidateModelNode>,
    paths:alloc::collections::BTreeMap<alloc::string::String,usize>,
}
#[cfg(feature="v12-installed-root")]
struct CandidateModels {
    fs:CandidateModelsFs,
    tree:CandidateModelTree,
}
#[cfg(feature="v12-installed-root")]
static CANDIDATE_MODELS:Once<Mutex<CandidateModels>>=Once::new();

pub(crate) const MODEL_INODE_BASE:u64=1<<63;

#[cfg(feature="v12-installed-root")]
impl CandidateModelTree {
    fn new()->Self{
        let root=alloc::string::String::from("/models");
        let mut paths=alloc::collections::BTreeMap::new();
        paths.insert(root.clone(),0);
        Self{nodes:alloc::vec![CandidateModelNode{path:root,parent:0,
            children:alloc::vec::Vec::new(),shard:None,gone:false}],paths}
    }
    fn insert(&mut self,parent:usize,name:&str,shard:Option<(usize,usize)>)->Result<usize,&'static str>{
        if name.len()>sosofs::layout::NAME_MAX || self.nodes[parent].shard.is_some(){
            return Err("invalid model tree component");
        }
        let path=alloc::format!("{}/{}",self.nodes[parent].path,name);
        if let Some(&id)=self.paths.get(&path){
            if shard.is_some() || self.nodes[id].shard.is_some(){return Err("model tree collision");}
            return Ok(id);
        }
        if self.nodes.len()>=65536{return Err("model tree node limit");}
        let id=self.nodes.len();
        self.nodes.push(CandidateModelNode{path:path.clone(),parent,children:alloc::vec::Vec::new(),shard,gone:false});
        self.paths.insert(path,id);
        self.nodes[parent].children.push(id);
        Ok(id)
    }
    /// Add the model with index `mi` in the catalog and its files, in order.
    fn add<'a>(&mut self,mi:usize,name:&str,files:impl Iterator<Item=&'a str>)->Result<(),&'static str>{
        let model=self.insert(0,name,None)?;
        for (si,file) in files.enumerate(){
            let mut parent=model;
            let mut parts=file.split('/').peekable();
            while let Some(part)=parts.next(){
                parent=self.insert(parent,part,if parts.peek().is_none(){Some((mi,si))}else{None})?;
            }
        }
        Ok(())
    }
    /// Remove the model with index `mi`; the ones after it move down one place.
    fn remove(&mut self,mi:usize,name:&str){
        let root=alloc::format!("/models/{name}");
        let below=alloc::format!("{root}/");
        let (nodes,paths)=(&mut self.nodes,&mut self.paths);
        paths.retain(|path,&mut id|{
            let gone=*path==root || path.starts_with(&below);
            if gone{nodes[id].gone=true;}
            !gone
        });
        let mut children=core::mem::take(&mut nodes[0].children);
        children.retain(|&id|!nodes[id].gone);
        nodes[0].children=children;
        for (m,_) in nodes.iter_mut().filter(|n|!n.gone).filter_map(|n|n.shard.as_mut()){
            if *m>mi{*m-=1;}
        }
    }
}
#[cfg(feature="v12-installed-root")]
impl CandidateModels {
    fn new(fs:CandidateModelsFs)->Result<Self,&'static str>{
        let mut tree=CandidateModelTree::new();
        for (mi,model) in fs.catalog_ref().models.iter().enumerate(){
            tree.add(mi,&model.name,model.shards.iter().map(|s|s.rel_path.as_str()))?;
        }
        Ok(Self{fs,tree})
    }
    fn node(&self,ino:u64)->Result<&CandidateModelNode,i64>{
        let index=ino.checked_sub(MODEL_INODE_BASE).and_then(|n|usize::try_from(n).ok()).ok_or(-soso_abi::ENOENT)?;
        self.tree.nodes.get(index).filter(|n|!n.gone).ok_or(-soso_abi::ENOENT)
    }
    fn metadata(&self,ino:u64)->Result<(u64,sosofs::layout::InodeItem,sosofs::layout::InodePermissions),i64>{
        let node=self.node(ino)?;
        let (kind,size,mode)=match node.shard{
            Some((m,s))=>(sosofs::layout::FT_FILE,self.fs.catalog_ref().models[m].shards[s].byte_len,0o444),
            None=>(sosofs::layout::FT_DIR,0,0o555),
        };
        Ok((ino,sosofs::layout::InodeItem{file_type:kind,_pad:[0;7],size:size.into(),mtime:0u64.into()},
            sosofs::layout::InodePermissions{uid:0,gid:0,mode}))
    }
}

#[cfg(feature="v12-installed-root")]
pub(crate) fn candidate_model_lookup(path:&str)->Result<u64,i64>{
    let models=CANDIDATE_MODELS.get().ok_or(-soso_abi::ENOENT)?.lock();
    models.tree.paths.get(path).map(|&n|MODEL_INODE_BASE+n as u64).ok_or(-soso_abi::ENOENT)
}
#[cfg(feature="v12-installed-root")]
pub(crate) fn candidate_model_metadata(ino:u64)->Result<(u64,sosofs::layout::InodeItem,sosofs::layout::InodePermissions),i64>{
    CANDIDATE_MODELS.get().ok_or(-soso_abi::ENOENT)?.lock().metadata(ino)
}
#[cfg(feature="v12-installed-root")]
pub(crate) fn candidate_model_path(ino:u64)->Result<alloc::string::String,i64>{
    let models=CANDIDATE_MODELS.get().ok_or(-soso_abi::ENOENT)?.lock();
    let node=models.node(ino)?;
    if node.shard.is_some(){return Err(-soso_abi::ENOTDIR);}
    Ok(node.path.clone())
}
#[cfg(feature="v12-installed-root")]
pub(crate) fn candidate_model_page(ino:u64,skip:usize,max:usize,posix:bool)
    ->Result<alloc::vec::Vec<(alloc::string::String,u64,u8)>,i64>{
    let models=CANDIDATE_MODELS.get().ok_or(-soso_abi::ENOENT)?.lock();
    let node=models.node(ino)?;
    if node.shard.is_some(){return Err(-soso_abi::ENOTDIR);}
    let mut out=alloc::vec::Vec::new();
    for i in skip..skip.saturating_add(max.min(64)){
        if posix && i<2 {
            let id=if i==0{ino}else{MODEL_INODE_BASE+node.parent as u64};
            out.push((alloc::string::String::from(if i==0{"."}else{".."}),id,sosofs::layout::FT_DIR));
            continue;
        }
        let Some(&child)=node.children.get(i-if posix{2}else{0}) else{break;};
        let child_ino=MODEL_INODE_BASE+child as u64;
        let entry=&models.tree.nodes[child];
        let name=entry.path.rsplit('/').next().ok_or(-soso_abi::EIO)?;
        out.push((alloc::string::String::from(name),child_ino,
            if entry.shard.is_some(){sosofs::layout::FT_FILE}else{sosofs::layout::FT_DIR}));
    }
    Ok(out)
}
#[cfg(feature="v12-installed-root")]
pub(crate) fn candidate_model_read(ino:u64,offset:usize,out:&mut [u8])->Result<usize,i64>{
    let mut models=CANDIDATE_MODELS.get().ok_or(-soso_abi::ENOENT)?.lock();
    let (mi,si)=models.node(ino)?.shard.ok_or(-soso_abi::EISDIR)?;
    let shard=models.fs.catalog_ref().models[mi].shards[si].clone();
    let n=shard.byte_len.saturating_sub(offset as u64).min(out.len() as u64) as usize;
    if n==0 {return Ok(0);}
    models.fs.read_range_checked(&shard,offset,&mut out[..n]).map_err(|_|-soso_abi::EIO)?;
    Ok(n)
}


/// A failed publication may or may not have reached the disk. Reading what is
/// mounted stays safe; writing again would not be, until the next boot.
#[cfg(feature="v12-installed-root")]
static CANDIDATE_MODELS_FENCED:core::sync::atomic::AtomicBool=core::sync::atomic::AtomicBool::new(false);

/// What an import or a removal starts from, and the device it may write to.
/// The caller holds the import lock: there is one writer at a time.
#[cfg(feature="v12-installed-root")]
pub(crate) fn candidate_models_writer()->Result<(crate::drivers::live_disk::CandidateModelsWriter,
    sosomfs::Superblock,sosomfs::Catalog),i64>{
    if CANDIDATE_MODELS_FENCED.load(core::sync::atomic::Ordering::Acquire){return Err(-soso_abi::EIO);}
    let dev=crate::drivers::live_disk::candidate_models_writer().map_err(|e|{
        println!("V12_MODELS_WRITE_REJECTED: {e}");
        -soso_abi::EIO
    })?;
    let models=CANDIDATE_MODELS.get().ok_or(-soso_abi::ENOENT)?.lock();
    // The volume may come from a smaller disk: what is published next takes
    // the whole partition.
    let mut sb=*models.fs.superblock();
    sosomfs::import::grow_superblock(&mut sb,dev.block_count());
    Ok((dev,sb,models.fs.catalog_ref().clone()))
}

/// Nothing here writes with the volume locked: a page fault of any process
/// waits for that lock with the process table taken.
#[cfg(feature="v12-installed-root")]
fn adopt_candidate_models(tree:CandidateModelTree,
    published:Result<(sosomfs::Superblock,sosomfs::Catalog),sosomfs::ImportError>)->Result<(),i64>{
    let (sb,catalog)=published.map_err(|e|{
        if e==sosomfs::ImportError::Io{
            CANDIDATE_MODELS_FENCED.store(true,core::sync::atomic::Ordering::Release);
            println!("V12_MODELS_FENCED: write failed; read-only until the next boot");
        }
        e.to_errno()
    })?;
    let mut models=CANDIDATE_MODELS.get().ok_or(-soso_abi::ENOENT)?.lock();
    println!("V12_MODELS_PUBLISHED generation={} models={}",sb.generation,catalog.models.len());
    models.fs.adopt(sb,catalog);
    models.tree=tree;
    Ok(())
}

#[cfg(feature="v12-installed-root")]
pub(crate) fn candidate_model_commit(session:sosomfs::ImportSession,
    dev:&mut crate::drivers::live_disk::CandidateModelsWriter)->Result<(),i64>{
    let (mut tree,count)={
        let models=CANDIDATE_MODELS.get().ok_or(-soso_abi::ENOENT)?.lock();
        (models.tree.clone(),models.fs.catalog_ref().models.len())
    };
    // Anything the next boot could not show is refused before it is written.
    let (name,files)=session.pending();
    tree.add(count,name,files).map_err(|_|-soso_abi::EINVAL)?;
    adopt_candidate_models(tree,session.commit_atomic(dev))
}

#[cfg(feature="v12-installed-root")]
pub(crate) fn candidate_model_remove(name:&str)->Result<(),i64>{
    let (mut dev,sb,catalog)=candidate_models_writer()?;
    let mi=catalog.models.iter().position(|m|m.name==name).ok_or(-soso_abi::ENOENT)?;
    let mut tree=CANDIDATE_MODELS.get().ok_or(-soso_abi::ENOENT)?.lock().tree.clone();
    tree.remove(mi,name);
    // Someone may still open it from here on: they will get ENOENT.
    if crate::task::model_in_use(|ino|ino.checked_sub(MODEL_INODE_BASE)
        .and_then(|n|tree.nodes.get(n as usize)).is_some_and(|n|n.gone)) {
        return Err(-soso_abi::EBUSY);
    }
    adopt_candidate_models(tree,sosomfs::import::remove_model(&mut dev,&sb,&catalog,name))
}

#[cfg(feature="v12-installed-root")]
pub(crate) fn mount_candidate_models() {
    if !crate::task::v12_io::root_candidate() || CANDIDATE_MODELS.get().is_some(){return;}
    let dev=match crate::drivers::live_disk::candidate_models_dev(){
        Ok(d)=>d,
        Err(e)=>{println!("V12_MODELS_RO_REJECTED: {e}");return;}
    };
    match Sosomfs::mount_checked_single(sosomfs::SingleDev::new(dev),cache_blocks_modelos()){
        Ok(mfs)=>{
            let models=mfs.catalog_ref().models.len();
            match CandidateModels::new(mfs){
                Ok(volume)=>{
                    CANDIDATE_MODELS.call_once(||Mutex::new(volume));
                    println!("V12_MODELS_RO_MOUNTED models={models}");
                }
                Err(e)=>println!("V12_MODELS_RO_REJECTED: {e}"),
            }
        }
        Err(e)=>println!("V12_MODELS_RO_REJECTED: {e:?}"),
    }
}


#[cfg(feature = "drv-live-disk")]
pub fn mount_models_for_recovery() -> bool {
    if crate::task::v12_io::root_test() {return false;}
    if MODELS.get().is_some() {
        return true;
    }
    let Some(models) = crate::drivers::live_disk::models_dev() else {
        return false;
    };
    match Sosomfs::mount_with_cache(
        sosomfs::SingleDev::new(ModelsDev::Live(models)),
        64,
    ) {
        Ok(mfs) => {
            MODELS.call_once(|| Mutex::new(mfs));
            true
        }
        Err(_) => false,
    }
}

#[cfg(feature = "drv-live-disk")]
fn mount_live() {
    // Device discovery reserves v12 and interrupted migration roots too.
    // Probe before recovery, which may move model partitions or write GPT.
    // Installed v12 requires a separate opt-in and a pinned root capability.
    use sosofs::layout::FormatMarker;
    let Some(mut root) = crate::drivers::live_disk::root_dev() else {
        println!("fs: live sin partición root");
        return;
    };
    #[cfg(feature = "v12-installed-root")]
    crate::drivers::conversion::resume(&mut root);
    match sosofs::migration::probe(&mut root) {
        Ok(markers) if markers.iter().any(|m| matches!(m,
            FormatMarker::Permissions12 | FormatMarker::Migrating | FormatMarker::UnknownSosofs)) => {
            if markers == [FormatMarker::Permissions12; 2] {
                let _fixture = match crate::drivers::live_disk::validate_v12_geometry(&root) {
                    Ok(fixture) => fixture,
                    Err(e) => {
                        println!("V12_GPT_GEOMETRY_REJECTED: {e}");
                        println!("V12_GPT_ROOT_NOT_MOUNTED: offline migration/recovery required");
                        return;
                    }
                };
                println!("V12_GPT_GEOMETRY_OK");
                let inspection = match crate::task::inspect_v12_boot(&mut root) {
                    // Only an installed machine has something to roll back to.
                    Ok(Some(e)) if cfg!(feature = "v12-installed-root") && !_fixture => {
                        println!("V12_GPT_INIT_UNUSABLE: {e}");
                        Ok(())
                    }
                    Ok(Some(e)) => Err(e),
                    Ok(None) => {
                        println!("V12_GPT_BOOT_INSPECTION_OK");
                        Ok(())
                    }
                    Err(e) => Err(e),
                };
                match inspection {
                    Ok(()) => {
                        #[cfg(feature = "v12-installed-root")]
                        if !_fixture {
                            if crate::task::v12_io::mount_gpt_root(&root) { return; }
                            println!("V12_INSTALLED_ROOT_REJECTED");
                            return;
                        }
                        #[cfg(feature = "v12-test-gpt-root")]
                        if _fixture {
                            if crate::task::v12_io::mount_root_test(RootDev::Live(root)) {
                                return;
                            }
                            println!("V12_GPT_ROOT_TEST_REJECTED");
                            return;
                        }
                    }
                    Err(e) => println!("V12_GPT_BOOT_INSPECTION_FAILED: {e}"),
                }
            }
            println!("V12_GPT_ROOT_NOT_MOUNTED: offline migration/recovery required");
            return;
        }
        Ok(_) => {}
        Err(e) => {
            println!("fs: live root probe failed ({e:?})");
            return;
        }
    }
    if crate::drivers::live_disk::protected_root()
        || crate::drivers::updslot::native_layout_detected() {
        println!("V12_GPT_ROOT_NOT_MOUNTED: protected or ambiguous native layout");
        return;
    }
    if !crate::fs_resize::recover_before_mount() {
        println!("fs: live abortado — recovery de resize incompleto");
        return;
    }
    let models_already = MODELS.get().is_some();
    #[cfg_attr(not(feature = "v12-installed-root"), allow(unused_mut))]
    let Some(mut root) = crate::drivers::live_disk::root_dev() else {
        println!("fs: live sin partición root");
        return;
    };
    #[cfg(feature = "v12-installed-root")]
    crate::drivers::conversion::attend_request(&mut root);
    let part_blocks = root.block_count();
    let cached = CachedBlockDevice::with_capacity(RootDev::Live(root), 512);
    match Sosofs::mount(cached) {
        Ok(mut fs) => {
            grow_root_if_needed(&mut fs, part_blocks);
            klogln!(
                "fs: sosofs live (generación {}, {} bloques)",
                fs.generation(),
                fs.block_count()
            );
            FS.call_once(|| crate::arch::percpu::TrackedMutex::new(fs, crate::arch::percpu::LOCK_FS));
        }
        Err(e) => println!("fs: live sosofs falló ({e:?})"),
    }

    if !models_already {
        if let Some(models) = crate::drivers::live_disk::models_dev() {
            let part_blocks = models.block_count();
            let cache_blocks = cache_blocks_modelos();
            match Sosomfs::mount_with_cache(
                sosomfs::SingleDev::new(ModelsDev::Live(models)),
                cache_blocks,
            ) {
                Ok(mut mfs) => {
                    grow_models_if_needed(&mut mfs, part_blocks);
                    klogln!(
                        "fs: sosomfs live (generación {}, {} bloques, caché {})",
                        mfs.generation(),
                        mfs.total_blocks(),
                        cache_blocks
                    );
                    for m in &mfs.catalog.models {
                        klogln!("fs:   modelo {} ({} shards)", m.name, m.shards.len());
                    }
                    MODELS.call_once(|| Mutex::new(mfs));
                }
                Err(e) => println!("fs: live sosomfs falló ({e:?})"),
            }
        }
    } else {
        klogln!("fs: sosomfs ya montado (recovery shrink)");
    }
    crate::fs_resize::finalize_after_mount();
}

fn pick_root_backend() -> Option<RootDev> {
    #[cfg(feature = "drv-virtio-blk")]
    if crate::drivers::virtio_blk::BLK0.get().is_some() {
        return Some(RootDev::Virtio(VirtioDev0));
    }
    #[cfg(feature = "drv-nvme")]
    if crate::drivers::nvme::present_slot(0) {
        klogln!("fs: sosofs en NVMe");
        return Some(RootDev::Nvme);
    }
    None
}

fn pick_models_backend(root_on_virtio: bool) -> Option<ModelsDev> {
    #[cfg(feature = "drv-nvme")]
    if crate::drivers::nvme::present_slot(1) {
        klogln!("fs: sosomfs en NVMe (ctrl 1)");
        return Some(ModelsDev::Nvme(1));
    }
    #[cfg(all(feature = "drv-nvme", feature = "drv-virtio-blk"))]
    if crate::drivers::nvme::present_slot(0) && root_on_virtio {
        klogln!("fs: sosomfs en NVMe");
        return Some(ModelsDev::Nvme(0));
    }
    #[cfg(feature = "drv-virtio-blk")]
    if crate::drivers::virtio_blk::BLK1.get().is_some() {
        klogln!("fs: sosomfs en virtio-blk 1");
        return Some(ModelsDev::Virtio(VirtioDev1));
    }
    None
}

pub fn init() {
    // The encrypted root is already mounted and there is no other one.
    if crate::task::v12_io::encrypted_root() { return; }
    #[cfg(feature = "drv-live-disk")]
    if crate::drivers::live_disk::active() {
        mount_live();
        return;
    }

    let Some(root_backend) = pick_root_backend() else {
        println!("fs: sin backend de bloque para sosofs");
        return;
    };

    let mut cached = CachedBlockDevice::with_capacity(root_backend, 512);
    use sosofs::layout::FormatMarker;
    if let Ok(markers) = sosofs::migration::probe(&mut cached) {
        if markers.iter().any(|m| matches!(m, FormatMarker::Permissions12 | FormatMarker::Migrating | FormatMarker::UnknownSosofs)) {
            if markers == [FormatMarker::Permissions12; 2] {
                match crate::task::inspect_v12_boot(&mut cached) {
                    Ok(None) => println!("V12_BOOT_INSPECTION_OK"),
                    Ok(Some(e)) | Err(e) => println!("V12_BOOT_INSPECTION_FAILED: {e}"),
                }
            }
            #[cfg(any(feature = "v12-test-root", feature = "v12-root"))]
            if markers == [FormatMarker::Permissions12; 2] {
                // Transfer the same probed backend; do not rediscover a
                // possibly different device. Only the distinct disposable
                // VirtIO write-test build may mount it writable.
                if crate::task::v12_io::mount_root_test(cached.into_inner()) { return; }
                println!("V12_ROOT_TEST_REJECTED");
                return;
            }
            println!("V12_ROOT_NOT_MOUNTED: permission-aware root activation disabled");
            return;
        }
    }
    let part_blocks = cached.block_count();
    match Sosofs::mount(cached) {
        Ok(mut fs) => {
            grow_root_if_needed(&mut fs, part_blocks);
            klogln!(
                "fs: sosofs montado (generación {}, {} bloques, caché 512)",
                fs.generation(),
                fs.block_count()
            );
            FS.call_once(|| crate::arch::percpu::TrackedMutex::new(fs, crate::arch::percpu::LOCK_FS));
        }
        Err(e) => println!("fs: sin sosofs en disco 0 ({e:?})"),
    }

    #[cfg(feature = "drv-virtio-blk")]
    let root_on_virtio = crate::drivers::virtio_blk::BLK0.get().is_some();
    #[cfg(not(feature = "drv-virtio-blk"))]
    let root_on_virtio = false;

    #[cfg(feature = "drv-virtio-blk")]
    if root_on_virtio && FS.get().is_some() && crate::task::v12_io::mount_secondary() {
        return;
    }
    if let Some(dev) = pick_models_backend(root_on_virtio) {
        let part_blocks = dev.block_count();
        let cache_blocks = cache_blocks_modelos();
        match Sosomfs::mount_with_cache(sosomfs::SingleDev::new(dev), cache_blocks) {
            Ok(mut mfs) => {
                grow_models_if_needed(&mut mfs, part_blocks);
                klogln!(
                    "fs: sosomfs montado (generación {}, {} bloques, caché {})",
                    mfs.generation(),
                    mfs.total_blocks(),
                    cache_blocks
                );
                for m in &mfs.catalog.models {
                    klogln!("fs:   modelo {} ({} shards)", m.name, m.shards.len());
                }
                MODELS.call_once(|| Mutex::new(mfs));
            }
            Err(e) => println!("fs: sin sosomfs ({e:?})"),
        }
    }
}

#[allow(dead_code)]
pub fn load_file_page(inode: u64, file_off: usize, page: &mut [u8; 4096]) -> Result<(), ()> {
    crate::vfs::read_file_range(inode, file_off, 4096, page).map_err(|_| ())
}

pub fn load_file_range(inode: u64, file_off: usize, out: &mut [u8]) -> Result<(), ()> {
    crate::vfs::read_file_range_direct(inode, file_off, out).map_err(|_| ())
}

pub fn load_file_range_racimo(inode: u64, file_off: usize, out: &mut [u8]) -> Result<(), ()> {
    crate::vfs::read_file_range_racimo(inode, file_off, out).map_err(|_| ())
}
