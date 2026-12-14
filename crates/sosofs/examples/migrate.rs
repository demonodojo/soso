//! Offline image migration. Never accepts raw devices; in-place mode is explicit.
use block_dev::{Block, BlockDevice, BlockError, BLOCK_SIZE};
use sosofs::layout::{FT_DIR, InodeItem, InodePermissions};
use sosofs::migration::{preflight, prepare, probe, publish_copy, verify_copy};
use sosofs::FsError;
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

const LIMIT: usize = 16_384;
type Result<T> = std::result::Result<T, String>;

struct Image { file: File, blocks: u64, writable: bool }
impl Image {
    fn open(path: &Path) -> Result<Self> {
        let file = File::open(path).map_err(|e| e.to_string())?;
        let meta = file.metadata().map_err(|e| e.to_string())?;
        if !meta.is_file() || meta.len() % BLOCK_SIZE as u64 != 0 {
            return Err("only block-aligned regular image files are supported".into());
        }
        Ok(Self { file, blocks: meta.len() / BLOCK_SIZE as u64, writable: false })
    }
}
impl BlockDevice for Image {
    fn block_count(&self) -> u64 { self.blocks }
    fn read_block(&mut self, b: u64, out: &mut Block) -> std::result::Result<(), BlockError> {
        if b >= self.blocks { return Err(BlockError::OutOfRange); }
        self.file.seek(SeekFrom::Start(b * BLOCK_SIZE as u64))
            .and_then(|_| self.file.read_exact(out)).map_err(|_| BlockError::Io)
    }
    fn write_block(&mut self, b: u64, data: &Block) -> std::result::Result<(), BlockError> {
        if !self.writable { return Err(BlockError::Io); }
        if b >= self.blocks { return Err(BlockError::OutOfRange); }
        self.file.seek(SeekFrom::Start(b * BLOCK_SIZE as u64))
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

struct Temp(PathBuf);
impl Drop for Temp {
    fn drop(&mut self) { let _ = std::fs::remove_file(&self.0); }
}

fn copy(src: &Path, dst: &Path) -> Result<()> {
    let mut source = Image::open(src)?;
    if std::fs::symlink_metadata(dst).is_ok() { return Err("destination already exists".into()); }
    let dir = dst.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    let mut temporary = None;
    for n in 0..128 {
        let path = dir.join(format!(".sosofs-migrate-{}-{n}.tmp", std::process::id()));
        let mut opts = OpenOptions::new();
        opts.read(true).write(true).create_new(true);
        #[cfg(unix)]
        { use std::os::unix::fs::OpenOptionsExt; opts.mode(0o600); }
        match opts.open(&path) {
            Ok(file) => { temporary = Some((Temp(path), file)); break; }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e.to_string()),
        }
    }
    let (temp, file) = temporary.ok_or("cannot create unique staging file")?;
    file.set_len(source.blocks * BLOCK_SIZE as u64).map_err(|e| e.to_string())?;
    let mut target = Image { file, blocks: source.blocks, writable: true };
    let report = publish_copy(&mut source, &mut target, LIMIT, locked_policy).map_err(fs_error)?;
    let verified = verify_copy(&mut source, &mut target, LIMIT).map_err(fs_error)?;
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
#[cfg(unix)]
fn in_place(target_path: &Path, backup_path: &Path, recover: bool) -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    use sosofs::migration::{stage_in_place, recover_in_place};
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
    let mut target = Image { file: target_file, blocks: tm.len() / BLOCK_SIZE as u64, writable: true };
    if recover {
        recover_in_place(&mut backup, &mut target, LIMIT).map_err(fs_error)?;
        println!("original generation restored; retain backup");
    } else {
        let report = stage_in_place(&mut backup, &mut target, LIMIT, locked_policy)
            .map_err(|e| format!("migration stopped: {e:?}; retain backup and inspect/recover offline"))?;
        println!("{report:?}; experimental v12 image, NOT bootable; retain backup");
    }
    Ok(())
}

fn run(args: &[String]) -> Result<()> {
    match args {
        [cmd, src] if cmd == "--probe" => {
            println!("{:?}", probe(&mut Image::open(Path::new(src))?).map_err(fs_error)?);
            Ok(())
        }
        [cmd, src] if cmd == "--check" => {
            println!("{:?}", preflight(&mut Image::open(Path::new(src))?).map_err(fs_error)?);
            Ok(())
        }
        [cmd, src, flag] if cmd == "--dry-run" && flag == "--locked-policy" => {
            println!("{:?}", prepare(&mut Image::open(Path::new(src))?, LIMIT, locked_policy).map_err(fs_error)?);
            Ok(())
        }
        [cmd, src, dst, flag] if cmd == "--copy" && flag == "--locked-policy" =>
            copy(Path::new(src), Path::new(dst)),
        #[cfg(unix)]
        [cmd, target, backup, policy, offline] if cmd == "--in-place" && policy == "--locked-policy" && offline == "--offline" =>
            in_place(Path::new(target), Path::new(backup), false),
        #[cfg(unix)]
        [cmd, target, backup, offline] if cmd == "--recover" && offline == "--offline" =>
            in_place(Path::new(target), Path::new(backup), true),
        [cmd, src, dst] if cmd == "--verify" => {
            println!("{:?}", verify_copy(&mut Image::open(Path::new(src))?,
                &mut Image::open(Path::new(dst))?, LIMIT).map_err(fs_error)?);
            Ok(())
        }
        _ => Err("usage: --probe SRC | --check SRC | --dry-run SRC --locked-policy | --copy SRC DST --locked-policy | --verify SRC DST | --in-place TARGET BACKUP --locked-policy --offline | --recover TARGET BACKUP --offline; offline regular image files only; v12 output is NOT bootable".into()),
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
        assert!(in_place(&target, &target, false).is_err());
        std::fs::hard_link(&target, &backup).unwrap();
        assert!(in_place(&target, &backup, false).is_err());
        std::fs::remove_file(&backup).unwrap();
        std::fs::copy(&target, &backup).unwrap();
        in_place(&target, &backup, false).unwrap();
        assert_eq!(std::fs::read(&backup).unwrap(), before);
        assert!(Sosofs::mount(FileBlockDevice::open(&target).unwrap()).is_err());
        in_place(&target, &backup, true).unwrap();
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
        assert!(copy(&src, &src).is_err());
        copy(&src, &dst).unwrap();
        let after = std::fs::read(&dst).unwrap();
        assert!(copy(&src, &dst).is_err());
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
        assert!(copy(&src, &rejected).is_err());
        assert!(!rejected.exists());
        assert_eq!(std::fs::read(&src).unwrap(), damaged);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
