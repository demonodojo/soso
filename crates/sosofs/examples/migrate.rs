//! Offline image migration. Never accepts raw devices; in-place mode is explicit.
use block_dev::{Block, BlockDevice, BlockError, BLOCK_SIZE};
use sosofs::layout::{FT_DIR, InodeItem, InodePermissions};
use sosofs::migration::{preflight, prepare_on_disk, probe, publish_copy_on_disk, verify_copy,
    geometry_work_limit,scratch_geometry};
use sosofs::policy::{classify, HomeOwner, ProductionPolicy};
use sosofs::FsError;
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

const LIMIT: usize = sosofs::migration::OFFLINE_LIMIT;
type Result<T> = std::result::Result<T, String>;
#[path = "migrate/gpt.rs"]
mod gpt;
#[path = "migrate/floor.rs"]
mod floor;
#[cfg(unix)]
#[path = "migrate/realign.rs"]
mod realign;

struct Image { file: File, offset: u64, blocks: u64, writable: bool }
impl Image {
    fn open(path: &Path) -> Result<Self> {
        let file = File::open(path).map_err(|e| e.to_string())?;
        let meta = file.metadata().map_err(|e| e.to_string())?;
        if !meta.is_file() || meta.len() % BLOCK_SIZE as u64 != 0 {
            return Err("only block-aligned regular image files are supported".into());
        }
        Ok(Self { file, offset: 0, blocks: meta.len() / BLOCK_SIZE as u64, writable: false })
    }

    fn select_partition(&mut self, number: Option<usize>) -> Result<()> {
        if let Some(number) = number {
            if self.offset != 0 { return Err("partition already selected".into()); }
            let (offset, length) = gpt::partition_bounds(&mut self.file,
                self.blocks * BLOCK_SIZE as u64, number)?;
            self.offset = offset;
            self.blocks = length / BLOCK_SIZE as u64;
        }
        Ok(())
    }

    fn open_selected(path: &Path, number: Option<usize>) -> Result<Self> {
        let mut image = Self::open(path)?;
        image.select_partition(number)?;
        Ok(image)
    }
}
impl BlockDevice for Image {
    fn block_count(&self) -> u64 { self.blocks }
    fn read_block(&mut self, b: u64, out: &mut Block) -> std::result::Result<(), BlockError> {
        if b >= self.blocks { return Err(BlockError::OutOfRange); }
        self.file.seek(SeekFrom::Start(self.offset + b * BLOCK_SIZE as u64))
            .and_then(|_| self.file.read_exact(out)).map_err(|_| BlockError::Io)
    }
    fn write_block(&mut self, b: u64, data: &Block) -> std::result::Result<(), BlockError> {
        if !self.writable { return Err(BlockError::Io); }
        if b >= self.blocks { return Err(BlockError::OutOfRange); }
        self.file.seek(SeekFrom::Start(self.offset + b * BLOCK_SIZE as u64))
            .and_then(|_| self.file.write_all(data)).map_err(|_| BlockError::Io)
    }
    fn flush(&mut self) -> std::result::Result<(), BlockError> {
        if !self.writable { return Err(BlockError::Io); }
        self.file.sync_all().map_err(|_| BlockError::Io)
    }
}

// Conservative demonstration policy, deliberately not a bootable system
// policy. A later release must supply an explicit installation policy.
fn locked_policy(_: u64, inode: &InodeItem) -> std::result::Result<InodePermissions, FsError> {
    Ok(InodePermissions { uid: 0, gid: 0, mode: if inode.file_type == FT_DIR { 0o700 } else { 0o600 } })
}
fn fs_error(e: FsError) -> String { format!("{e:?}") }

/// Which permission policy the operator chose. `Locked` is the demonstration
/// policy; `Production` derives owners and modes from paths and contents.
enum Policy { Locked, Production(ProductionPolicy) }

/// Parse `--locked-policy` or `--production-policy [--home NAME:UID:GID]...`.
fn parse_policy(args: &[String]) -> Result<Policy> {
    match args {
        [flag] if flag == "--locked-policy" => Ok(Policy::Locked),
        [flag, rest @ ..] if flag == "--production-policy" => {
            if rest.len() % 2 != 0 { return Err("--home needs NAME:UID:GID".into()); }
            let mut homes: Vec<HomeOwner> = Vec::new();
            for pair in rest.chunks(2) {
                if pair[0] != "--home" { return Err(format!("unexpected argument {}", pair[0])); }
                let h = HomeOwner::parse(&pair[1]).ok_or_else(|| format!("invalid --home {}", pair[1]))?;
                if homes.iter().any(|o| o.name == h.name) { return Err(format!("duplicate --home {}", h.name)); }
                homes.push(h);
            }
            Ok(Policy::Production(ProductionPolicy { homes }))
        }
        _ => Err("expected --locked-policy or --production-policy [--home NAME:UID:GID]...".into()),
    }
}

/// Build the per-inode callback. The production policy first walks the
/// source read-only to learn paths and executability.
fn policy_fn<D: BlockDevice>(policy: Policy, source: &mut D)
    -> Result<Box<dyn FnMut(u64, &InodeItem) -> std::result::Result<InodePermissions, FsError>>> {
    Ok(match policy {
        Policy::Locked => Box::new(locked_policy),
        Policy::Production(p) => {
            let limit=geometry_work_limit(source);
            let facts=classify(source,limit).map_err(fs_error)?;
            Box::new(move |ino, item| p.permissions(&facts, ino, item))
        }
    })
}

struct Temp(PathBuf);
impl Drop for Temp {
    fn drop(&mut self) { let _ = std::fs::remove_file(&self.0); }
}

/// Create an independent private regular scratch image. Logical size
/// is determined by geometry; the host filesystem may allocate sparsely.
/// The operator can select a disk-backed directory instead of tmpfs.
fn temporary_image(dir:&Path,kind:&str,blocks:u64)->Result<(Temp,Image)>{
    let bytes=blocks.checked_mul(BLOCK_SIZE as u64).ok_or("scratch size overflow")?;
    let mut serial=0u64;
    loop{
        let path=dir.join(format!(".sosofs-{kind}-{}-{serial}.tmp",std::process::id()));
        let mut opts=OpenOptions::new();
        opts.read(true).write(true).create_new(true);
        #[cfg(unix)]
        {use std::os::unix::fs::OpenOptionsExt;opts.mode(0o600);}
        match opts.open(&path){
            Ok(file)=>{
                let temp=Temp(path);
                file.set_len(bytes).map_err(|e|e.to_string())?;
                return Ok((temp,Image{file,offset:0,blocks,writable:true}));
            },
            Err(e) if e.kind()==std::io::ErrorKind::AlreadyExists=>{
                serial=serial.checked_add(1).ok_or("temporary name space exhausted")?;
            },
            Err(e)=>return Err(e.to_string()),
        }
    }
}

fn scratch_image<D:BlockDevice>(source:&mut D,default_dir:&Path,limit:usize)->Result<(Temp,Image)>{
    let geometry=scratch_geometry(source,limit).map_err(fs_error)?;
    let dir=std::env::var_os("SOSO_MIGRATION_SCRATCH_DIR").map(PathBuf::from);
    temporary_image(dir.as_deref().unwrap_or(default_dir),"scratch",geometry.required_blocks())
}

#[cfg(test)]
fn copy(src: &Path, dst: &Path, policy: Policy) -> Result<()> {
    copy_selected(src, dst, policy, None)
}

fn copy_selected(src: &Path, dst: &Path, policy: Policy, partition: Option<usize>) -> Result<()> {
    let mut source = Image::open_selected(src, partition)?;
    #[cfg(unix)]
    source.file.try_lock_shared().map_err(|e|format!("source lock: {e:?}"))?;
    let policy = policy_fn(policy, &mut source)?;
    if std::fs::symlink_metadata(dst).is_ok() { return Err("destination already exists".into()); }
    let dir = dst.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    let limit=geometry_work_limit(&source);
    let (_scratch_temp,mut work)=scratch_image(&mut source,dir,limit)?;
    let (temp,mut target)=temporary_image(dir,"migrate",source.blocks)?;
    let report=publish_copy_on_disk(&mut source,&mut work,&mut target,limit,policy).map_err(fs_error)?;
    let verified=verify_copy(&mut source,&mut target,limit).map_err(fs_error)?;
    target.file.sync_all().map_err(|e| e.to_string())?;
    drop(target);
    // Atomic no-clobber publication in the same directory. Unlike rename,
    // hard_link fails if dst appears concurrently, even if it is a symlink.
    std::fs::hard_link(&temp.0, dst).map_err(|e| e.to_string())?;
    #[cfg(unix)]
    File::open(dir).and_then(|f| f.sync_all())
        .map_err(|e| format!("verified copy published, directory sync failed: {e}"))?;
    println!("prepared {report:?}; verified {verified:?}");
    Ok(())
}


// Offline in-place operations are deliberately restricted to regular,
// unaliased Unix image files. Advisory locks protect cooperating tools;
// the administrator must also stop every non-cooperating writer.
#[cfg(all(unix, test))]
fn in_place(target_path: &Path, backup_path: &Path, migrate: Option<Policy>) -> Result<()> {
    in_place_selected(target_path, backup_path, migrate, None)
}

#[cfg(unix)]
fn in_place_selected(target_path: &Path, backup_path: &Path, migrate: Option<Policy>, partition: Option<usize>) -> Result<()> {
    in_place_checked(target_path, backup_path, migrate, partition, None)
}

#[cfg(unix)]
fn in_place_checked(target_path: &Path, backup_path: &Path, migrate: Option<Policy>, partition: Option<usize>, required_floor: Option<&str>) -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    let checked = |path: &Path| -> Result<std::fs::Metadata> {
        let m = std::fs::symlink_metadata(path).map_err(|e| e.to_string())?;
        if !m.is_file() || m.nlink() != 1 || m.len() % BLOCK_SIZE as u64 != 0 {
            return Err("only unaliased, block-aligned regular image files are supported".into());
        }
        Ok(m)
    };
    let bm = checked(backup_path)?;
    let tm = checked(target_path)?;
    if (bm.dev(), bm.ino()) == (tm.dev(), tm.ino()) {
        return Err("backup and target must be independent files".into());
    }
    let backup = Image::open(backup_path)?;
    let target_file = OpenOptions::new().read(true).write(true).open(target_path)
        .map_err(|e| e.to_string())?;
    let actual_b = backup.file.metadata().map_err(|e| e.to_string())?;
    let actual_t = target_file.metadata().map_err(|e| e.to_string())?;
    if !actual_b.is_file() || !actual_t.is_file() || actual_b.nlink() != 1 || actual_t.nlink() != 1
        || (actual_b.dev(), actual_b.ino(), actual_b.len()) != (bm.dev(), bm.ino(), bm.len())
        || (actual_t.dev(), actual_t.ino(), actual_t.len()) != (tm.dev(), tm.ino(), tm.len()) {
        return Err("image identity changed while opening".into());
    }
    backup.file.try_lock_shared().map_err(|e| format!("backup lock: {e:?}"))?;
    target_file.try_lock().map_err(|e| format!("target lock: {e:?}"))?;
    // Ensure the backup's file contents and directory entry are durable
    // before the first target mutation. Never write into the backup.
    backup.file.sync_all().map_err(|e| format!("backup sync: {e}"))?;
    let parent = backup_path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    File::open(parent).and_then(|f| f.sync_all()).map_err(|e| format!("backup directory sync: {e}"))?;
    let mut backup = backup;
    let mut target = Image { file: target_file, offset: 0, blocks: tm.len() / BLOCK_SIZE as u64, writable: true };
    // Validate the GPT only after obtaining the exclusive disk-image lock.
    // The backup is always a standalone, exact-size partition image.
    if let Some(required) = required_floor {
        if partition != Some(2) || migrate.is_none() {
            return Err("--require-floor is only for migration of installed root partition 2".into());
        }
        floor::check_esp(&mut target.file, tm.len(), required)?;
    }
    // A root left misaligned by an older installer moves to a block
    // boundary while it migrates; see realign.rs for the protocol.
    if partition == Some(2) {
        let bytes = tm.len();
        match migrate {
            None => if realign::recover(&mut target.file, bytes, backup_path, &mut backup)?.is_some() {
                return Ok(());
            },
            Some(policy) => if let Some(plan) = realign::plan(&mut target.file, bytes, 2)? {
                let policy = policy_fn(policy, &mut backup)?;
                return realign::migrate(target.file, bytes, backup_path, &mut backup, plan, policy);
            } else {
                return in_place_aligned(target, backup, Some(policy), partition, parent);
            },
        }
    }
    in_place_aligned(target, backup, migrate, partition, parent)
}

#[cfg(unix)]
fn in_place_aligned(mut target: Image, mut backup: Image, migrate: Option<Policy>, partition: Option<usize>, scratch_dir:&Path) -> Result<()> {
    use sosofs::migration::{stage_in_place_on_disk, recover_in_place};
    target.select_partition(partition)?;
    if partition.is_some() && target.blocks != backup.blocks {
        return Err("backup must be an exact-size standalone partition image".into());
    }
    let Some(policy) = migrate else {
        let limit=geometry_work_limit(&backup);
        recover_in_place(&mut backup,&mut target,limit).map_err(fs_error)?;
        println!("original generation restored; retain backup");
        return Ok(());
    };
    {
        let policy = policy_fn(policy, &mut backup)?;
        let limit=geometry_work_limit(&backup);
        let (_temp,mut work)=scratch_image(&mut backup,scratch_dir,limit)?;
        let report = stage_in_place_on_disk(&mut backup,&mut work,&mut target,limit,policy)
            .map_err(|e| format!("migration stopped: {e:?}; retain backup and inspect/recover offline"))?;
        println!("{report:?}; experimental v12 image, NOT bootable; retain backup");
    }
    Ok(())
}

/// Explicit, experimental floor publication on an offline regular GPT image.
#[cfg(unix)]
fn publish_floor(path: &Path, running: &str, required: &str) -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    let before = std::fs::symlink_metadata(path).map_err(|e| e.to_string())?;
    if !before.is_file() || before.nlink() != 1 || before.len() % BLOCK_SIZE as u64 != 0 {
        return Err("only unaliased, block-aligned regular image files are supported".into());
    }
    let mut disk = OpenOptions::new().read(true).write(true).open(path).map_err(|e| e.to_string())?;
    let actual = disk.metadata().map_err(|e| e.to_string())?;
    if !actual.is_file() || actual.nlink() != 1
        || (actual.dev(), actual.ino(), actual.len()) != (before.dev(), before.ino(), before.len())
    {
        return Err("image identity changed while opening".into());
    }
    disk.try_lock().map_err(|e| format!("image lock: {e:?}"))?;
    let mut root = Image { file: disk.try_clone().map_err(|e| e.to_string())?,
        offset: 0, blocks: actual.len() / BLOCK_SIZE as u64, writable: false };
    root.select_partition(Some(2))?;
    let mut fs = sosofs::Sosofs::mount(root).map_err(fs_error)?;
    let ino = fs.resolve("/etc/soso-release").map_err(fs_error)?;
    let release = fs.read_file(ino).map_err(fs_error)?;
    let release = std::str::from_utf8(&release).map_err(|_| "invalid root release file")?;
    let mut versions = release.lines().filter_map(|line| line.strip_prefix("version="));
    if versions.next() != Some(running) || versions.next().is_some() {
        return Err("root release does not match the operator's certified release".into());
    }
    drop(fs);
    floor::publish_esp(&mut disk, actual.len(), running, required)?;
    println!("floor {required} persisted and verified; frontier certification remains external");
    Ok(())
}

/// Lock an existing image before selecting its filesystem geometry.
#[cfg(unix)]
fn open_maintenance_image(path: &Path, partition: Option<usize>) -> Result<Image> {
    use std::os::unix::fs::MetadataExt;
    let before=std::fs::symlink_metadata(path).map_err(|e|e.to_string())?;
    if !before.is_file() || before.nlink()!=1 || before.len()%BLOCK_SIZE as u64!=0 {
        return Err("only unaliased, block-aligned regular image files are supported".into());
    }
    let file=OpenOptions::new().read(true).write(true).open(path).map_err(|e|e.to_string())?;
    let actual=file.metadata().map_err(|e|e.to_string())?;
    if !actual.is_file() || actual.nlink()!=1 ||
        (actual.dev(),actual.ino(),actual.len())!=(before.dev(),before.ino(),before.len()) {
        return Err("image identity changed while opening".into());
    }
    file.try_lock().map_err(|e|format!("image lock: {e:?}"))?;
    let mut image=Image{file,offset:0,blocks:actual.len()/BLOCK_SIZE as u64,writable:true};
    image.select_partition(partition)?;
    Ok(image)
}

/// Initialize a new, empty root partition in an offline regular GPT image.
/// This is candidate-image preparation, not a physical disk installer.
#[cfg(unix)]
fn create_v12_root(src: &Path, path: &Path, partition: usize) -> Result<()> {
    let mut image=open_maintenance_image(path,Some(partition))?;
    // The operator selected a new partition, not an existing installation.
    // Refuse even a volume with wiped headers if it still contains data.
    let mut block=[0;BLOCK_SIZE];
    for b in 0..image.blocks {
        image.read_block(b,&mut block).map_err(|e|format!("blank partition check: {e:?}"))?;
        if block.iter().any(|&v|v!=0) {
            return Err("selected partition is not empty; refusing to overwrite".into());
        }
    }
    let stats=sosofs::builder::build_v12_image_with_layers(src,&[],&mut image,
        &sosofs::policy::ProductionPolicy::default())
        .map_err(|e|format!("fresh root build stopped: {e:?}; discard the candidate image"))?;
    let report=sosofs::migration::check_v12(image,LIMIT).map_err(fs_error)?;
    if report.unreferenced_blocks!=0 {return Err("fresh root verification found leaked blocks".into());}
    println!("fresh v12 root: {stats:?}; verified {report:?}; experimental, not boot-certified");
    Ok(())
}

/// Grow within already available capacity. Never change GPT or file length.
#[cfg(unix)]
fn grow_v12(path: &Path, blocks: u64, partition: Option<usize>) -> Result<()> {
    let image=open_maintenance_image(path,partition)?;
    if blocks>image.blocks { return Err("requested size exceeds selected image or partition capacity".into()); }
    let mut editor=sosofs::migration::OfflineV12::open(image,LIMIT).map_err(fs_error)?;
    let old=editor.fs().block_count();
    if blocks<old { return Err("shrinking a v12 filesystem is not supported".into()); }
    editor.grow_checked(blocks,LIMIT)
        .map_err(|e|format!("grow stopped: {e:?}; retain backup and inspect offline before retrying"))?;
    // Verify a fresh mount on the same exclusively locked file handle.
    let mut editor=sosofs::migration::OfflineV12::open(editor.into_device(),LIMIT).map_err(fs_error)?;
    let report=editor.verify_integrity(LIMIT).map_err(fs_error)?;
    if editor.fs().block_count()!=blocks || report.unreferenced_blocks!=0 {
        return Err("post-grow verification failed; retain backup and inspect offline".into());
    }
    println!("v12 grew from {old} to {blocks} blocks ({} bytes/block); verified {report:?}",BLOCK_SIZE);
    Ok(())
}

/// Explicit, offline repair of unreachable allocation bits only.
#[cfg(unix)]
fn reclaim_v12(path: &Path, partition: Option<usize>) -> Result<()> {
    let image=open_maintenance_image(path,partition)?;
    let mut editor=sosofs::migration::OfflineV12::open(image,LIMIT).map_err(fs_error)?;
    let before=editor.verify_integrity(LIMIT).map_err(fs_error)?;
    let reclaimed=editor.reclaim_unreferenced(LIMIT)
        .map_err(|e|format!("repair stopped: {e:?}; retain backup and inspect offline before retrying"))?;
    let mut editor=sosofs::migration::OfflineV12::open(editor.into_device(),LIMIT).map_err(fs_error)?;
    let after=editor.verify_integrity(LIMIT).map_err(fs_error)?;
    if reclaimed!=before.unreferenced_blocks || after.unreferenced_blocks!=0
        || after.inodes!=before.inodes || after.dirents!=before.dirents
        || after.extents!=before.extents || after.data_blocks!=before.data_blocks {
        return Err("post-repair verification failed; retain backup and inspect offline".into());
    }
    println!("reclaimed {reclaimed} unreferenced blocks; verified {after:?}");
    Ok(())
}

fn run(args: &[String]) -> Result<()> {
    let (partition, args) = match args {
        [flag, number, rest @ ..] if flag == "--partition" => {
            let n = number.parse::<usize>().map_err(|_| "invalid GPT partition number")?;
            if n == 0 { return Err("GPT partition numbers start at one".into()); }
            (Some(n), rest)
        }
        _ => (None, args),
    };
    if let [flag, required, rest @ ..] = args {
        if flag == "--require-floor" {
            #[cfg(unix)]
            if let [cmd, target, backup, policy @ .., offline] = rest {
                if cmd == "--in-place" && offline == "--offline" {
                    return in_place_checked(Path::new(target), Path::new(backup),
                        Some(parse_policy(policy)?), partition, Some(required));
                }
            }
            return Err("--require-floor VERSION requires --partition 2 --in-place ... --offline".into());
        }
    }
    match args {
        #[cfg(unix)]
        [cmd, target, running, required, certified, offline]
            if cmd == "--publish-floor" && certified == "--frontier-certified"
                && offline == "--offline" && partition == Some(2) =>
            publish_floor(Path::new(target), running, required),
        [cmd, src] if cmd == "--probe" => {
            println!("{:?}", probe(&mut Image::open_selected(Path::new(src), partition)?).map_err(fs_error)?);
            Ok(())
        }
        [cmd, src] if cmd == "--check" => {
            println!("{:?}", preflight(&mut Image::open_selected(Path::new(src), partition)?).map_err(fs_error)?);
            Ok(())
        }
        [cmd, src, policy @ ..] if cmd == "--dry-run" => {
            let policy = parse_policy(policy)?;
            let mut image = Image::open_selected(Path::new(src), partition)?;
            #[cfg(unix)]
            image.file.try_lock_shared().map_err(|e|format!("source lock: {e:?}"))?;
            let limit=geometry_work_limit(&image);
            let policy=policy_fn(policy,&mut image)?;
            let dir=Path::new(src).parent().filter(|p|!p.as_os_str().is_empty()).unwrap_or(Path::new("."));
            let (_temp,mut work)=scratch_image(&mut image,dir,limit)?;
            println!("{:?}",prepare_on_disk(&mut image,&mut work,limit,policy).map_err(fs_error)?);
            Ok(())
        }
        [cmd, src, dst, policy @ ..] if cmd == "--copy" =>
            copy_selected(Path::new(src), Path::new(dst), parse_policy(policy)?, partition),
        #[cfg(unix)]
        [cmd, target, backup, rest @ .., offline] if cmd == "--in-place" && offline == "--offline" =>
            in_place_selected(Path::new(target), Path::new(backup), Some(parse_policy(rest)?), partition),
        #[cfg(unix)]
        [cmd, target, backup, offline] if cmd == "--recover" && offline == "--offline" =>
            in_place_selected(Path::new(target), Path::new(backup), None, partition),
        #[cfg(unix)]
        [cmd, src, target, offline] if cmd == "--create-v12-root" && offline == "--offline" && partition.is_some() =>
            create_v12_root(Path::new(src),Path::new(target),partition.unwrap()),
        #[cfg(unix)]
        [cmd, src, blocks, offline] if cmd == "--grow-v12" && offline == "--offline" => {
            let blocks=blocks.parse::<u64>().map_err(|_|"invalid target block count")?;
            grow_v12(Path::new(src),blocks,partition)
        }
        #[cfg(unix)]
        [cmd, src, offline] if cmd == "--reclaim-v12" && offline == "--offline" =>
            reclaim_v12(Path::new(src),partition),
        [cmd, src] if cmd == "--fsck-v12" => {
            let image = Image::open_selected(Path::new(src), partition)?;
            let report = sosofs::migration::check_v12(image, LIMIT).map_err(fs_error)?;
            println!("{report:?}");
            if report.unreferenced_blocks != 0 {
                return Err("unreferenced allocated blocks; no repair attempted".into());
            }
            Ok(())
        }
        [cmd, src, dst] if cmd == "--verify" => {
            #[cfg(unix)]
            if partition == Some(2) {
                let mut target = Image::open_selected(Path::new(dst), partition)?;
                if let Some(report) = realign::verify(Path::new(src), &mut target)? {
                    println!("{report}");
                    return Ok(());
                }
            }
            let mut source=Image::open(Path::new(src))?;
            let mut target=Image::open_selected(Path::new(dst),partition)?;
            let limit=geometry_work_limit(&source);
            println!("{:?}",verify_copy(&mut source,&mut target,limit).map_err(fs_error)?);
            Ok(())
        }
        _ => Err("usage: --partition 2 --publish-floor IMAGE RUNNING FLOOR --frontier-certified --offline (regular images only) | [--partition N] [--require-floor VERSION (installed root migration only)] --probe SRC | --check SRC | --fsck-v12 SRC | --partition N --create-v12-root ROOTFS IMAGE --offline | --reclaim-v12 SRC --offline | --grow-v12 IMAGE BLOCKS --offline | --dry-run SRC POLICY | --copy SRC DST POLICY | --verify SRC DST | --in-place TARGET BACKUP POLICY --offline | --recover TARGET BACKUP --offline; POLICY = --locked-policy | --production-policy [--home NAME:UID:GID]...; offline regular image files only; SOSO_MIGRATION_SCRATCH_DIR selects temporary workspace directory; --partition N selects GPT source for probe/check/dry-run/copy/fsck, GPT target for in-place/recover/verify/grow/reclaim/create-v12-root; backup is a standalone partition image; v12 output is NOT production-certified".into()),
    }
}
fn main() {
    if let Err(e) = run(&std::env::args().skip(1).collect::<Vec<_>>()) {
        eprintln!("{e}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use block_dev::FileBlockDevice;
    use sosofs::{builder::build_image, Sosofs};
    use sosofs::layout::ROOT_INODE;

    #[cfg(unix)]
    #[test]
    fn fresh_v12_root_only_initializes_blank_selected_partition() {
        let dir=std::env::temp_dir().join(format!("sosofs-fresh-gpt-{}",std::process::id()));
        let _=std::fs::remove_dir_all(&dir);
        std::fs::create_dir(&dir).unwrap();
        let tree=dir.join("tree");
        std::fs::create_dir_all(tree.join("bin")).unwrap();
        std::fs::write(tree.join("bin/init"),b"\x7fELFtest").unwrap();
        let disk=dir.join("disk.img");
        let at=64*512;
        let end=1088*512;
        let mut original=gpt::fixture(false);
        // Nonzero data outside the selected root must remain untouched.
        original[2048*512..3072*512].fill(0xa5);
        let mut not_blank=original.clone();
        not_blank[at+3*BLOCK_SIZE]=1;
        std::fs::write(&disk,&not_blank).unwrap();
        assert!(create_v12_root(&tree,&disk,3).is_err());
        assert_eq!(std::fs::read(&disk).unwrap(),not_blank);
        std::fs::write(&disk,&original).unwrap();
        create_v12_root(&tree,&disk,3).unwrap();
        let after=std::fs::read(&disk).unwrap();
        assert_eq!(&after[..at],&original[..at]);
        assert_eq!(&after[end..],&original[end..]);
        let mut editor=sosofs::migration::OfflineV12::open(
            Image::open_selected(&disk,Some(3)).unwrap(),LIMIT).unwrap();
        let init=editor.fs().resolve("/bin/init").unwrap();
        assert_eq!(editor.fs().inode_permissions(init).unwrap().mode,0o755);
        assert_eq!(editor.fs().read_file(init).unwrap(),b"\x7fELFtest");
        assert_eq!(editor.verify_integrity(LIMIT).unwrap().unreferenced_blocks,0);
        drop(editor);
        assert!(create_v12_root(&tree,&disk,3).is_err());
        assert_eq!(std::fs::read(&disk).unwrap(),after);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn offline_v12_grow_respects_partition_bounds_and_rejects_unsafe_inputs() {
        let dir=std::env::temp_dir().join(format!("sosofs-grow-{}",std::process::id()));
        let _=std::fs::remove_dir_all(&dir);
        std::fs::create_dir(&dir).unwrap();
        let tree=dir.join("tree");
        std::fs::create_dir(&tree).unwrap();
        let legacy=dir.join("legacy.img");
        let v12=dir.join("v12.img");
        let disk=dir.join("disk.img");
        let mut dev=FileBlockDevice::create(&legacy,64).unwrap();
        build_image(&tree,&mut dev).unwrap();
        let mut fs=Sosofs::mount(dev).unwrap();
        fs.create_file(ROOT_INODE,"hello",b"preserved",0).unwrap();
        fs.commit().unwrap();
        drop(fs);
        copy(&legacy,&v12,Policy::Locked).unwrap();
        let original=std::fs::read(&v12).unwrap();
        // GPT fixture: p3 is 128 blocks and p5 is a neighbour.
        let mut image=gpt::fixture(false);
        let at=64*512;
        let end=1088*512;
        image[at..at+original.len()].copy_from_slice(&original);
        std::fs::write(&disk,&image).unwrap();
        assert!(grow_v12(&disk,129,Some(3)).is_err());
        assert!(grow_v12(&disk,63,Some(3)).is_err());
        assert!(grow_v12(&legacy,64,None).is_err());
        assert_eq!(std::fs::read(&disk).unwrap(),image);
        let alias=dir.join("alias.img");
        std::fs::hard_link(&disk,&alias).unwrap();
        assert!(grow_v12(&disk,128,Some(3)).is_err());
        std::fs::remove_file(alias).unwrap();
        let lock=OpenOptions::new().read(true).write(true).open(&disk).unwrap();
        lock.try_lock().unwrap();
        assert!(grow_v12(&disk,128,Some(3)).is_err());
        drop(lock);
        grow_v12(&disk,128,Some(3)).unwrap();
        let after=std::fs::read(&disk).unwrap();
        assert_eq!(&after[..at],&image[..at]);
        assert_eq!(&after[end..],&image[end..]);
        let mut editor=sosofs::migration::OfflineV12::open(
            Image::open_selected(&disk,Some(3)).unwrap(),LIMIT).unwrap();
        assert_eq!(editor.fs().block_count(),128);
        let ino=editor.fs().resolve("/hello").unwrap();
        assert_eq!(editor.fs().read_file(ino).unwrap(),b"preserved");
        assert_eq!(editor.verify_integrity(LIMIT).unwrap().unreferenced_blocks,0);
        drop(editor);
        grow_v12(&disk,128,Some(3)).unwrap();
        assert_eq!(std::fs::read(&disk).unwrap(),after);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// An older installer left the root two sectors past a block boundary.
    /// Migration moves it to the boundary; recovery puts every byte back.
    #[cfg(unix)]
    #[test]
    fn misaligned_root_migrates_aligned_and_recovers_exactly() {
        let dir = std::env::temp_dir().join(format!("sosofs-realign-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir(&dir).unwrap();
        let tree = dir.join("tree");
        std::fs::create_dir(&tree).unwrap();
        let target = dir.join("disk.img");
        let backup = dir.join("root-v11.img");
        // 128 blocks from LBA 66, as the installer leaves it (66 % 8 == 2).
        let (first, last) = (66u64, 66 + 128 * 8 - 1);
        let mut dev = FileBlockDevice::create(&backup, 128).unwrap();
        build_image(&tree, &mut dev).unwrap();
        let mut fs = Sosofs::mount(dev).unwrap();
        fs.create_file(ROOT_INODE, "hello", b"legacy contents", 0).unwrap();
        fs.commit().unwrap();
        drop(fs);
        let original = std::fs::read(&backup).unwrap();
        let mut disk = gpt::fixture_root(first, last);
        let at = first as usize * 512;
        disk[at..at + original.len()].copy_from_slice(&original);
        disk[(last as usize + 1) * 512..(last as usize + 513) * 512].fill(0xa5);
        std::fs::write(&target, &disk).unwrap();

        // A tail block in use cannot be dropped.
        assert!(realign::Shrunk::new(&mut Image::open(&backup).unwrap(), 3).is_err());

        // A rejected policy must fail before creating the durable
        // recovery record or touching even the old root headers.
        {
            let mut file=OpenOptions::new().read(true).write(true).open(&target).unwrap();
            let bytes=file.metadata().unwrap().len();
            let plan=realign::plan(&mut file,bytes,2).unwrap().unwrap();
            let mut original_image=Image::open(&backup).unwrap();
            assert!(realign::migrate(file,bytes,&backup,&mut original_image,plan,
                |_,_|Err(FsError::Corrupt)).is_err());
        }
        assert!(!realign::sidecar(&backup).exists());
        assert_eq!(std::fs::read(&target).unwrap(),disk);
        assert_eq!(std::fs::read(&backup).unwrap(),original);


        in_place_selected(&target, &backup, Some(Policy::Locked), Some(2)).unwrap();
        assert!(realign::sidecar(&backup).exists());
        assert_eq!(std::fs::read(&backup).unwrap(), original);
        let moved = std::fs::read(&target).unwrap();
        let neighbour = (last as usize + 1) * 512..(last as usize + 513) * 512;
        assert!(moved[neighbour.clone()] == disk[neighbour], "neighbouring partition changed");
        assert!(moved[..first as usize * 512] == disk[..first as usize * 512] || {
            // Only the primary GPT before the root may change.
            moved[3 * 512..first as usize * 512] == disk[3 * 512..first as usize * 512]
        }, "sectors before the root changed");
        let len = moved.len() as u64;
        // The aligned extent loses the block the shift cuts into.
        assert_eq!(gpt::partition_bounds(&mut std::io::Cursor::new(&moved), len, 2).unwrap(),
            (72 * 512, 127 * 4096));
        let image = Image::open_selected(&target, Some(2)).unwrap();
        assert_eq!(sosofs::migration::check_v12(image, LIMIT).unwrap().unreferenced_blocks, 0);
        run(&["--partition".into(), "2".into(), "--verify".into(),
            backup.to_str().unwrap().into(), target.to_str().unwrap().into()]).unwrap();
        // A second migration with the same backup is refused.
        assert!(in_place_selected(&target, &backup, Some(Policy::Locked), Some(2)).is_err());
        assert_eq!(std::fs::read(&target).unwrap(), moved);

        in_place_selected(&target, &backup, None, Some(2)).unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), disk, "recovery is not byte-exact");
        assert!(!realign::sidecar(&backup).exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn gpt_partition_migration_preserves_other_partitions_and_both_tables() {
        let dir = std::env::temp_dir().join(format!("sosofs-gpt-cli-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let tree = dir.join("tree");
        std::fs::create_dir(&tree).unwrap();
        let target = dir.join("disk.img");
        let backup = dir.join("p3-v11.img");
        let copy = dir.join("p3-copy-v12.img");
        let mut dev = FileBlockDevice::create(&backup, 128).unwrap();
        build_image(&tree, &mut dev).unwrap();
        let mut fs = Sosofs::mount(dev).unwrap();
        fs.create_file(ROOT_INODE, "hello", b"legacy contents", 0).unwrap();
        fs.commit().unwrap();
        drop(fs);
        let original = std::fs::read(&backup).unwrap();
        let mut disk = gpt::fixture(false);
        let offset = 64 * 512;
        let end = offset + original.len();
        disk[offset..end].copy_from_slice(&original);
        disk[2048*512..3072*512].fill(0xa5);
        std::fs::write(&target, &disk).unwrap();
        let outside_unchanged = |actual: &[u8]| {
            assert_eq!(actual.len(), disk.len());
            assert_eq!(&actual[..offset], &disk[..offset]);
            assert_eq!(&actual[end..], &disk[end..]);
        };

        // Wrong partition, overlapping/invalid GPT and aliases must never
        // change even one byte of the whole disk.
        assert!(in_place_selected(&target, &backup, Some(Policy::Locked), Some(5)).is_err());
        assert_eq!(std::fs::read(&target).unwrap(), disk);
        let mut corrupt = disk.clone();
        corrupt[512+16] ^= 1;
        std::fs::write(&target, &corrupt).unwrap();
        assert!(in_place_selected(&target, &backup, Some(Policy::Locked), Some(3)).is_err());
        assert_eq!(std::fs::read(&target).unwrap(), corrupt);
        std::fs::write(&target, &disk).unwrap();

        // Copy publishes a standalone filesystem, leaving GPT untouched.
        copy_selected(&target, &copy, Policy::Locked, Some(3)).unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), disk);
        verify_copy(&mut Image::open(&backup).unwrap(), &mut Image::open(&copy).unwrap(), LIMIT).unwrap();

        in_place_selected(&target, &backup, Some(Policy::Locked), Some(3)).unwrap();
        outside_unchanged(&std::fs::read(&target).unwrap());
        assert_eq!(std::fs::read(&backup).unwrap(), original);
        let image = Image::open_selected(&target, Some(3)).unwrap();
        assert_eq!(sosofs::migration::check_v12(image, LIMIT).unwrap().unreferenced_blocks, 0);
        verify_copy(&mut Image::open(&backup).unwrap(),
            &mut Image::open_selected(&target, Some(3)).unwrap(), LIMIT).unwrap();

        in_place_selected(&target, &backup, None, Some(3)).unwrap();
        outside_unchanged(&std::fs::read(&target).unwrap());
        let mut restored = Sosofs::mount(Image::open_selected(&target, Some(3)).unwrap()).unwrap();
        let ino = restored.resolve("/hello").unwrap();
        assert_eq!(restored.read_file(ino).unwrap(), b"legacy contents");
        drop(restored);
        assert_eq!(std::fs::read(&backup).unwrap(), original);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn in_place_requires_independent_backup_and_can_restore() {
        let dir = std::env::temp_dir().join(format!("sosofs-in-place-cli-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let tree = dir.join("tree");
        std::fs::create_dir(&tree).unwrap();
        let target = dir.join("target.img");
        let backup = dir.join("backup.img");
        let mut dev = FileBlockDevice::create(&target, 128).unwrap();
        build_image(&tree, &mut dev).unwrap();
        let mut fs = Sosofs::mount(dev).unwrap();
        fs.create_file(ROOT_INODE, "hello", b"legacy contents", 0).unwrap();
        drop(fs);
        let before = std::fs::read(&target).unwrap();
        assert!(in_place(&target, &target, Some(Policy::Locked)).is_err());
        std::fs::hard_link(&target, &backup).unwrap();
        assert!(in_place(&target, &backup, Some(Policy::Locked)).is_err());
        std::fs::remove_file(&backup).unwrap();
        std::fs::copy(&target, &backup).unwrap();
        in_place(&target, &backup, Some(Policy::Locked)).unwrap();
        assert_eq!(std::fs::read(&backup).unwrap(), before);
        assert!(Sosofs::mount(FileBlockDevice::open(&target).unwrap()).is_err());
        in_place(&target, &backup, None).unwrap();
        let mut fs = Sosofs::mount(FileBlockDevice::open(&target).unwrap()).unwrap();
        let ino = fs.resolve("/hello").unwrap();
        assert_eq!(fs.read_file(ino).unwrap(), b"legacy contents");
        drop(fs);
        assert_eq!(std::fs::read(&backup).unwrap(), before);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn copy_is_verified_and_never_overwrites_source_or_existing_destination() {
        let dir = std::env::temp_dir().join(format!("sosofs-migrate-cli-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let tree = dir.join("tree");
        std::fs::create_dir(&tree).unwrap();
        let src = dir.join("source.img");
        let dst = dir.join("target.img");
        let mut dev = FileBlockDevice::create(&src, 128).unwrap();
        build_image(&tree, &mut dev).unwrap();
        let mut fs = Sosofs::mount(dev).unwrap();
        fs.create_file(ROOT_INODE, "hello", b"legacy contents", 0).unwrap();
        drop(fs);
        let before = std::fs::read(&src).unwrap();
        assert!(copy(&src, &src, Policy::Locked).is_err());
        copy(&src, &dst, Policy::Locked).unwrap();
        let after = std::fs::read(&dst).unwrap();
        assert!(copy(&src, &dst, Policy::Locked).is_err());
        assert_eq!(std::fs::read(&src).unwrap(), before);
        assert_eq!(std::fs::read(&dst).unwrap(), after);
        assert!(verify_copy(&mut Image::open(&src).unwrap(), &mut Image::open(&dst).unwrap(), LIMIT).is_ok());
        // Corrupt a source extent; the administration tool must never
        // publish the invalid copy at the requested destination.
        let mut fs = Sosofs::mount(FileBlockDevice::open(&src).unwrap()).unwrap();
        let ino = fs.resolve("/hello").unwrap();
        let (min, max) = sosofs::layout::Key::range(ino, sosofs::layout::KIND_EXTENT);
        let mut items = Vec::new();
        fs.scan_range(min, max, &mut items).unwrap();
        use zerocopy::FromBytes;
        let (extent, _) = sosofs::layout::ExtentItem::read_from_prefix(&items[0].1[..]).unwrap();
        let mut dev = fs.into_device();
        let mut block = [0; BLOCK_SIZE];
        let b = extent.start_block.get();
        dev.read_block(b, &mut block).unwrap();
        block[0] ^= 1;
        dev.write_block(b, &block).unwrap();
        dev.flush().unwrap();
        drop(dev);
        let damaged = std::fs::read(&src).unwrap();
        let rejected = dir.join("rejected.img");
        assert!(copy(&src, &rejected, Policy::Locked).is_err());
        assert!(!rejected.exists());
        assert_eq!(std::fs::read(&src).unwrap(), damaged);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn parse_policy_accepts_only_well_formed_homes() {
        let v = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(matches!(parse_policy(&v(&["--locked-policy"])), Ok(Policy::Locked)));
        match parse_policy(&v(&["--production-policy", "--home", "ana:1000:100"])) {
            Ok(Policy::Production(p)) => assert_eq!(p.homes.len(), 1),
            _ => panic!("production policy not parsed"),
        }
        assert!(matches!(parse_policy(&v(&["--production-policy"])), Ok(Policy::Production(_))));
        for bad in [&["--production-policy", "--home"][..], &["--production-policy", "--home", "ana:0:0"],
            &["--production-policy", "--home", "a:1:1", "--home", "a:2:2"], &["--production-policy", "--x", "a:1:1"],
            &[], &["--locked-policy", "--home", "a:1:1"]] {
            assert!(parse_policy(&v(bad)).is_err(), "{bad:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn in_place_with_production_policy_marks_executables() {
        let dir = std::env::temp_dir().join(format!("sosofs-in-place-prod-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let tree = dir.join("tree");
        std::fs::create_dir(&tree).unwrap();
        let target = dir.join("target.img");
        let backup = dir.join("backup.img");
        let mut dev = FileBlockDevice::create(&target, 128).unwrap();
        build_image(&tree, &mut dev).unwrap();
        let mut fs = Sosofs::mount(dev).unwrap();
        fs.create_file(ROOT_INODE, "prog", b"\x7fELFbody", 0).unwrap();
        fs.create_file(ROOT_INODE, "data", b"plain", 0).unwrap();
        fs.commit().unwrap();
        drop(fs);
        std::fs::copy(&target, &backup).unwrap();
        in_place(&target, &backup, Some(parse_policy(&["--production-policy".to_string()]).unwrap())).unwrap();
        let mut v12 = sosofs::migration::OfflineV12::open(FileBlockDevice::open(&target).unwrap(), LIMIT).unwrap();
        let fs = v12.fs();
        let prog = fs.resolve("/prog").unwrap();
        let data = fs.resolve("/data").unwrap();
        assert_eq!(fs.inode_permissions(prog).unwrap().mode, 0o755);
        assert_eq!(fs.inode_permissions(data).unwrap().mode, 0o644);
        drop(v12);
        in_place(&target, &backup, None).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
