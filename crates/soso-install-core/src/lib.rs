//! Installs soso on a disk, with a v12 root, from a live medium.
//!
//! The live is a source of files, not an image to clone: the target gets its
//! own partition table, a boot partition formatted from scratch, and a root
//! written file by file with v12 owners and modes.
//!
//! Order matters, because power can go at any write:
//!
//! 1. both superblocks of the new root are fenced: "soso, not finished";
//! 2. partition table, boot partition, files, models;
//! 3. everything is read back and checked;
//! 4. one write publishes both v12 superblocks. That is the commit.
//!
//! Until step 4 the target has no root to boot and can simply be installed
//! again. The models of a previous installation are never written to.
//!
//! No I/O of its own: disks come in through [`Disk`], so the host can cut the
//! power at every write.
#![cfg_attr(not(feature = "std"), no_std)]

extern crate alloc;

mod boot;
mod device;
mod plan;
mod root;
mod target;

pub use boot::{KERNEL_LONG, KERNEL_SHORT};
pub use plan::{ESP_SECTORS, Layout, PlanError, Range, plan};
pub use target::{FENCE_NOTE, State, Target, inspect};

use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use gptdisk::Guid;

pub const SECTOR: usize = 512;
/// Largest transfer, the limit of the raw disk system calls.
pub const CHUNK: usize = 512 * 1024;
/// Sectors per sosofs block.
pub(crate) const PER_BLOCK: u64 = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IoError;

/// A whole disk in 512-byte sectors. Transfers are at most [`CHUNK`] bytes.
pub trait Disk {
    fn sectors(&self) -> u64;
    fn read(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), IoError>;
    fn write(&mut self, lba: u64, buf: &[u8]) -> Result<(), IoError>;
    /// What was written so far must survive a power cut.
    fn flush(&mut self) -> Result<(), IoError>;
}

/// What failed, in words for the person installing.
pub type Failure = &'static str;

/// Where the live keeps what is going to be installed.
#[derive(Debug, Clone, Copy)]
pub struct Source {
    pub esp: Range,
    pub root: Range,
    /// Bytes in use by files, metadata included.
    pub root_used_sectors: u64,
    /// Models partition, cut at the last sector in use.
    pub models: Option<Range>,
}

/// What makes this installation different from any other.
pub struct Personal {
    /// Seed for partition GUIDs; not a secret.
    pub seed: u64,
    /// Seeds of the SSH host keys (Ed25519, ML-DSA-65): secret, from the system.
    pub host_key: [u8; 32],
    pub host_mldsa: [u8; 32],
    /// `SOSOWIFI.TXT`, see [`wifi`].
    pub wifi: String,
    /// ISO date, or empty without a clock.
    pub date: String,
    /// Seconds since the epoch, for the files created here.
    pub now: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    Table,
    Boot,
    Files,
    Models,
    Verify,
    Publish,
}

pub struct Installed {
    pub esp_guid: Guid,
    pub files: u64,
}

/// Locate the parts of the live.
pub fn source<D: Disk>(disk: &mut D) -> Result<Source, Failure> {
    let (hdr, entries) = target::table(disk).ok_or("el live no tiene una tabla de particiones legible")?;
    let part = |i| plan::range_of(&hdr, &entries, i);
    let esp = part(0).ok_or("el live no tiene partición de arranque")?;
    let root = part(1).ok_or("el live no tiene partición de sistema")?;
    let used = sosofs::uso::bloques_en_uso(|b, buf| disk.read(root.first + b * PER_BLOCK, buf).is_ok())
        .ok_or("no puedo leer el sistema del live")?;
    let models = part(2).and_then(|p| {
        let used = target::models_used(disk, p)?;
        (used > 0 && used <= p.sectors()).then(|| Range { first: p.first, last: p.first + used - 1 })
    });
    Ok(Source { esp, root, root_used_sectors: used * PER_BLOCK, models })
}

/// Networks for the new installation: the ones the live is using, then those
/// the target already knew.
pub fn wifi(live: &str, before: &str) -> String {
    use soso_red_core::wifi::{MAX_REDES, formatear_redes, parsear_redes};
    let mut nets = parsear_redes(live);
    for old in parsear_redes(before) {
        if nets.len() < MAX_REDES && nets.iter().all(|n| n.ssid != old.ssid) {
            nets.push(old);
        }
    }
    formatear_redes(&nets)
}

/// The networks saved in a live or installed boot partition.
pub fn wifi_in_esp<D: Disk>(disk: &mut D, esp: Range) -> String {
    target::esp_wifi(disk, esp)
}

/// Copies of the root before giving up on a live which keeps writing. On a slow
/// stick the desktop may still be saving its wallpaper during the first ones.
const COPY_ATTEMPTS: u32 = 5;

/// Install. Whoever calls has already asked for permission, retired a
/// protected root and stopped writers of the live.
pub fn install<S: Disk, T: Disk>(
    live: &mut S,
    from: &Source,
    disk: &mut T,
    layout: &Layout,
    own: &Personal,
    progress: &mut dyn FnMut(Step, u64, u64),
) -> Result<Installed, Failure> {
    let mut rng = gptdisk::Rng::new(own.seed);
    progress(Step::Table, 0, 0);
    fence(disk, layout, &own.wifi)?;
    let esp_guid = plan::write_table(disk, layout, &mut rng)?;

    progress(Step::Boot, 0, 0);
    let boot = boot::write(live, from, disk, layout, own, &esp_guid, rng.next_u64() as u32)?;

    // The live keeps running. Whoever writes to its root could reuse blocks
    // that are being read, so a copy only counts if nothing was published.
    let mut before = superblocks(live, from)?;
    let mut attempts = 0;
    let files = loop {
        let files = root::write(live, from, disk, layout, own, &mut |done, total| progress(Step::Files, done, total));
        let after = superblocks(live, from)?;
        if after == before {
            break files?;
        }
        attempts += 1;
        if attempts == COPY_ATTEMPTS {
            return Err("el sistema del live no deja de cambiar; cierra programas y repite");
        }
        before = after;
    };

    if let (Some(src), Some(dst), false) = (from.models, layout.models, layout.keep_models) {
        copy(live, src, disk, dst.first, &mut |done, total| progress(Step::Models, done, total))?;
    }

    disk.flush().map_err(|_| "el disco no confirma lo escrito")?;
    progress(Step::Verify, 0, 0);
    plan::verify_table(disk, layout)?;
    boot::verify(disk, layout, &boot)?;
    root::verify(disk, layout, &files)?;

    progress(Step::Publish, 0, 0);
    root::publish(disk, layout, &files)?;
    Ok(Installed { esp_guid, files: files.inodes })
}

/// Recognised by the installer as its own and by nobody as a root: no loader
/// or kernel mounts the format before v11. It carries the networks, which for a
/// moment are nowhere else on the disk.
fn fence<T: Disk>(disk: &mut T, layout: &Layout, wifi: &str) -> Result<(), Failure> {
    let mut both = vec![0u8; 2 * block_dev::BLOCK_SIZE];
    for sb in both.chunks_exact_mut(block_dev::BLOCK_SIZE) {
        sb[..8].copy_from_slice(&sosofs::layout::MAGIC_V10);
    }
    if let Some(note) = both[target::FENCE_NOTE..].get_mut(..wifi.len()) {
        note.copy_from_slice(wifi.as_bytes());
    }
    disk.write(layout.root.first, &both)
        .and_then(|()| disk.flush())
        .map_err(|_| "no pude escribir en el disco")
}

fn superblocks<S: Disk>(live: &mut S, from: &Source) -> Result<Vec<u8>, Failure> {
    let mut both = vec![0u8; 2 * block_dev::BLOCK_SIZE];
    live.read(from.root.first, &mut both).map_err(|_| "no puedo leer el sistema del live")?;
    Ok(both)
}

fn copy<S: Disk, T: Disk>(
    live: &mut S,
    src: Range,
    disk: &mut T,
    first: u64,
    progress: &mut dyn FnMut(u64, u64),
) -> Result<(), Failure> {
    let total = src.sectors();
    let mut buf: Vec<u8> = vec![0; CHUNK];
    let mut done = 0;
    while done < total {
        let n = (total - done).min((CHUNK / SECTOR) as u64);
        let part = &mut buf[..n as usize * SECTOR];
        live.read(src.first + done, part).map_err(|_| "no pude leer los modelos del live")?;
        disk.write(first + done, part).map_err(|_| "no pude copiar los modelos")?;
        done += n;
        progress(done, total);
    }
    Ok(())
}
