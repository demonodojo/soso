//! Volumes that share the space of one disk. Experimental: no installed
//! system uses it.
//!
//! Space is handed out in units of 64 KiB when a volume first writes to them,
//! and taken back when its filesystem says that it no longer needs them. What
//! belongs to whom is in a copy-on-write tree inside the pool itself, read as
//! needed, so nothing but the disk bounds its size.
//!
//! A volume behaves like a disk: writes to space it already has go straight to
//! their place, and `flush` makes everything before it durable. A power cut
//! may lose or keep any write since the last `flush`, as in a disk; it never
//! mixes volumes, nor shows what another one had left behind.
#![cfg_attr(not(test), no_std)]

extern crate alloc;

mod check;
mod pool;
mod shared;
mod tree;
#[cfg(test)]
mod tests;

pub use check::Report;
pub use shared::{PoolLock, SharedVolume};
pub use pool::{Pool, Region, Space, Usage, VolumeDevice};

/// Blocks of 4 KiB in a unit.
pub const UNIT_BLOCKS: u64 = 16;
pub type VolumeId = u64;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    Io,
    /// There is no pool, or none that this version can read.
    NoPool,
    Corrupt,
    NoSpace,
    /// The volume has reached its own limit.
    Quota,
    UnknownVolume,
    VolumeExists,
    OutOfRange,
    TooSmall,
    /// A previous error left the outcome of a write unknown: open it again.
    Poisoned,
}

/// What a volume may take, in blocks. The guarantee is kept free for it.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Policy {
    pub limit: u64,
    pub guarantee: u64,
}

const TABLE: [u32; 256] = {
    let mut table = [0; 256];
    let mut i = 0;
    while i < 256 {
        let (mut crc, mut bit) = (i as u32, 0);
        while bit < 8 {
            crc = if crc & 1 != 0 { crc >> 1 ^ 0x82f6_3b78 } else { crc >> 1 };
            bit += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
};

pub(crate) fn crc32c(bytes: &[u8]) -> u32 {
    !bytes.iter().fold(!0, |crc, &b| crc >> 8 ^ TABLE[(crc as u8 ^ b) as usize])
}

pub(crate) fn u64_at(b: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(b[at..at + 8].try_into().expect("eight bytes"))
}
