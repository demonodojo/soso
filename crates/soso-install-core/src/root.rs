//! The v12 root, file by file.
use crate::device::Blocks;
use crate::{CHUNK, Disk, Failure, Layout, Personal, Source};
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use block_dev::BLOCK_SIZE;
use sosofs::image::{FinishedImage, ImageError, ImageWriter};
use sosofs::layout::{FT_DIR, FT_FILE, FT_SYMLINK, ROOT_INODE};
use sosofs::policy::ProductionPolicy;
use sosofs::{CachedBlockDevice, FsError};

/// Of the live, or of the machine it was started on; not of the system.
const NOT_INSTALLED: &[&str] = &[
    "etc/soso-live.bytes",
    "etc/grub-linux.txt",
    "etc/wifi.conf",
    "etc/ssh_id",
    "etc/ssh_id.pub",
    "etc/ssh_host_key",
    "etc/ssh_host_mldsa",
    "var/lib/soso-update",
];
/// Directories that are installed empty.
const EMPTIED: &[&str] = &["var/log", "tmp"];
/// Several extents per request to the live, which is a slow USB stick.
const READ_AHEAD: usize = 2 * 1024 * 1024;

pub(crate) fn write<S: Disk, T: Disk>(
    live: &mut S,
    from: &Source,
    disk: &mut T,
    layout: &Layout,
    own: &Personal,
    progress: &mut dyn FnMut(u64, u64),
) -> Result<FinishedImage, Failure> {
    let policy = ProductionPolicy::default();
    let source = CachedBlockDevice::with_capacity(Blocks::new(live, from.root), 1024);
    let mut fs = sosofs::image::mount_any(source).map_err(|_| "no puedo leer el sistema del live")?;
    let mut blocks = Blocks::new(disk, layout.root);
    let mut img = ImageWriter::new(&mut blocks, Some(&policy)).map_err(told)?;
    let total = from.root_used_sectors * crate::SECTOR as u64;
    let mut done = 0u64;
    let mut release = false;

    let first = img.alloc_inode();
    let mut ahead = Vec::new();
    // (inode in the live, inode here, path without leading slash)
    let mut pending = vec![(ROOT_INODE, first, String::new())];
    while let Some((dir, here, rel)) = pending.pop() {
        let st = fs.stat_inode(dir).map_err(unread)?;
        img.put_dir(here, &rel, st.mtime.get()).map_err(told)?;
        if rel == "etc" {
            for (name, key) in [("ssh_host_key", &own.host_key), ("ssh_host_mldsa", &own.host_mldsa)] {
                let ino = img.alloc_inode();
                img.put_dirent(here, name, ino).map_err(told)?;
                img.put_bytes(ino, FT_FILE, &alloc::format!("etc/{name}"), own.now, key).map_err(told)?;
            }
        }
        if EMPTIED.contains(&rel.as_str()) {
            continue;
        }
        for (name, child) in fs.read_dir(dir).map_err(unread)? {
            let path = if rel.is_empty() { name.clone() } else { alloc::format!("{rel}/{name}") };
            if NOT_INSTALLED.contains(&path.as_str()) {
                continue;
            }
            let st = fs.stat_inode(child).map_err(unread)?;
            let ino = img.alloc_inode();
            img.put_dirent(here, &name, ino).map_err(told)?;
            match st.file_type {
                FT_DIR => pending.push((child, ino, path)),
                FT_SYMLINK => {
                    let to = fs.readlink(child).map_err(unread)?;
                    img.put_bytes(ino, FT_SYMLINK, &path, st.mtime.get(), to.as_bytes()).map_err(told)?;
                }
                FT_FILE => {
                    release |= path == "etc/soso-release";
                    let size = st.size.get();
                    let (mut at, mut taken) = (0u64, 0usize);
                    ahead.clear();
                    img.put_file(ino, FT_FILE, &path, st.mtime.get(), size, &mut |out| {
                        if taken == ahead.len() {
                            let n = (size - at).min(READ_AHEAD as u64) as usize;
                            ahead.resize(n, 0);
                            fs.read_file_range(child, at as usize, n, &mut ahead).map_err(|_| ImageError::Source)?;
                            at += n as u64;
                            taken = 0;
                        }
                        // Extents and read-ahead are both whole multiples of 128 KiB.
                        out.copy_from_slice(ahead.get(taken..taken + out.len()).ok_or(ImageError::Source)?);
                        taken += out.len();
                        done += out.len() as u64;
                        Ok(())
                    })
                    .map_err(told)?;
                    progress(done.min(total), total);
                }
                _ => return Err("el sistema del live está dañado"),
            }
        }
    }
    if !release {
        return Err("el live no dice qué versión es (/etc/soso-release)");
    }
    img.finish().map_err(told)
}

fn unread(_: FsError) -> Failure {
    "no puedo leer un archivo del live"
}

fn told(e: ImageError) -> Failure {
    match e {
        ImageError::Device => "no pude escribir los archivos en el disco",
        ImageError::DiskFull => "los archivos no caben en la partición de sistema",
        ImageError::Source => "no puedo leer un archivo del live",
        ImageError::NameTooLong | ImageError::Invalid => "el live tiene un archivo que v12 no admite",
    }
}

/// Every node, reference and file checksum, as `fsck` would.
pub(crate) fn verify<T: Disk>(disk: &mut T, layout: &Layout, image: &FinishedImage) -> Result<(), Failure> {
    let dev = Blocks::unpublished(disk, layout.root, &image.superblock);
    match sosofs::migration::check_v12(dev, sosofs::migration::OFFLINE_LIMIT) {
        Ok(report) if report.unreferenced_blocks == 0 => Ok(()),
        _ => Err("los archivos no se leen como se escribieron"),
    }
}

/// Both superblocks in a single write: after it the kernel protects the disk
/// and would refuse a second one.
pub(crate) fn publish<T: Disk>(disk: &mut T, layout: &Layout, image: &FinishedImage) -> Result<(), Failure> {
    const FAILED: Failure = "no pude dar por terminada la instalación";
    let mut both = vec![0u8; 2 * BLOCK_SIZE];
    for sb in both.chunks_exact_mut(BLOCK_SIZE) {
        sb.copy_from_slice(&image.superblock);
    }
    disk.flush().map_err(|_| FAILED)?;
    disk.write(layout.root.first, &both).map_err(|_| FAILED)?;
    disk.flush().map_err(|_| FAILED)?;
    let mut back = vec![0u8; both.len()];
    disk.read(layout.root.first, &mut back).map_err(|_| FAILED)?;
    if back == both { Ok(()) } else { Err(FAILED) }
}

const _: () = assert!(READ_AHEAD % (sosofs::layout::EXTENT_MAX_BLOCKS as usize * BLOCK_SIZE) == 0 && CHUNK % BLOCK_SIZE == 0);
