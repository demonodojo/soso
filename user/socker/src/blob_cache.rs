//! Verified OCI blob cache. Store fixed-size segments so even backends
//! that buffer a whole open file do not buffer the whole registry blob.
use super::*;
use sha2::{Digest, Sha256};
use soso_http::{BodySink, HttpError};

const CACHE: &str = "/var/imagenes/.blob-cache/sha256";
const SEGMENT: usize = 1024 * 1024;
pub const MAX_BLOB: u64 = 512 * 1024 * 1024;

fn hex_digest(digest: &str) -> Result<&str, String> {
    let hex = digest.strip_prefix("sha256:").ok_or("unsupported blob digest")?;
    if hex.len() != 64 || !hex.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) {
        return Err("invalid blob digest".into());
    }
    Ok(hex)
}

fn segment_path(dir: &str, index: u64) -> String {
    format!("{dir}/{index:08x}")
}

fn require_directory(path: &str) -> Result<(), String> {
    mkdir_p(path)?;
    let mut st = abi::Stat::default();
    if sys::lstat(path, &mut st) < 0 || st.file_type != abi::FT_DIR {
        return Err("blob cache path is not a directory".into());
    }
    Ok(())
}

pub struct SegmentSink<'a> {
    dir: &'a str,
    expected: u64,
    received: u64,
    index: u64,
    pending: Vec<u8>,
    hash: Sha256,
}

impl<'a> SegmentSink<'a> {
    fn new(dir: &'a str, expected: u64) -> Self {
        Self { dir, expected, received: 0, index: 0,
            pending: Vec::with_capacity(SEGMENT), hash: Sha256::new() }
    }

    fn flush_segment(&mut self) -> Result<(), HttpError> {
        if self.pending.is_empty() { return Ok(()); }
        escribir(&segment_path(self.dir, self.index), &self.pending)
            .map_err(|_| HttpError::Io("blob cache write failed"))?;
        self.index += 1;
        self.pending.clear();
        Ok(())
    }

    fn finish(mut self, digest: &str) -> Result<(), String> {
        if self.received != self.expected {
            return Err("incomplete blob".into());
        }
        let actual = format!("sha256:{:x}", self.hash.clone().finalize());
        if actual != digest { return Err("blob SHA-256 mismatch".into()); }
        self.flush_segment().map_err(|_| "blob cache write failed")?;
        Ok(())
    }
}

impl BodySink for SegmentSink<'_> {
    fn write_body(&mut self, mut bytes: &[u8]) -> Result<(), HttpError> {
        let next = self.received.checked_add(bytes.len() as u64).ok_or(HttpError::Parse)?;
        if next > self.expected { return Err(HttpError::Io("blob exceeds expected size")); }
        self.hash.update(bytes);
        while !bytes.is_empty() {
            let n = (SEGMENT - self.pending.len()).min(bytes.len());
            self.pending.extend_from_slice(&bytes[..n]);
            bytes = &bytes[n..];
            if self.pending.len() == SEGMENT { self.flush_segment()?; }
        }
        self.received = next;
        Ok(())
    }
}

fn exact_segment_count(dir: &str, expected: u64) -> Result<bool, String> {
    let fd = sys::open(dir, abi::O_RDONLY);
    if fd < 0 { return Err("cannot enumerate blob cache entry".into()); }
    let result = (|| {
        let mut entries = [abi::Dirent::default(); 32];
        let mut count = 0u64;
        loop {
            let n = sys::getdents(fd as u64, &mut entries);
            if n == -abi::EINTR { continue; }
            if n < 0 { return Err("cannot enumerate blob segments".into()); }
            if n == 0 { return Ok(count == expected); }
            let n = n as usize;
            if n % abi::DIRENT_SIZE != 0 || n / abi::DIRENT_SIZE > entries.len() {
                return Err("invalid blob directory enumeration".into());
            }
            for entry in &entries[..n / abi::DIRENT_SIZE] {
                let name = libsoso::str_hasta_nul(entry.name_bytes());
                if !name.is_empty() && name != "." && name != ".." {
                    count += 1;
                    if count > expected { return Ok(false); }
                }
            }
        }
    })();
    let _ = sys::close(fd as u64);
    result
}

/// Recheck bytes on disk rather than trusting a directory name or provenance
/// file. A cache entry is only usable for the exact expected size and hash.
fn verify_dir(dir: &str, digest: &str, size: u64) -> Result<(), String> {
    visit_verified(dir, digest, size, |_| Ok(()))
}

/// The visitor sees bytes before the final hash comparison. It must not
/// publish results until this function succeeds.
fn visit_verified<F>(dir: &str, digest: &str, size: u64, mut visit: F) -> Result<(), String>
where F: FnMut(&[u8]) -> Result<(), &'static str> {
    let mut st = abi::Stat::default();
    if sys::lstat(dir, &mut st) < 0 || st.file_type != abi::FT_DIR {
        return Err("blob cache entry is not a directory".into());
    }
    let mut hash = Sha256::new();
    let mut remaining = size;
    let mut index = 0u64;
    let mut buffer = alloc::vec![0u8; 64 * 1024];
    while remaining > 0 {
        let length = remaining.min(SEGMENT as u64);
        let path = segment_path(dir, index);
        if sys::lstat(&path, &mut st) < 0 || st.file_type != abi::FT_FILE || st.size != length {
            return Err("missing or invalid blob segment".into());
        }
        let fd = sys::open(&path, abi::O_RDONLY);
        if fd < 0 { return Err("cannot open blob segment".into()); }
        let result = (|| {
            if sys::fstat(fd as u64, &mut st) < 0 || st.file_type != abi::FT_FILE || st.size != length {
                return Err("invalid opened blob segment");
            }
            let mut left = length;
            while left > 0 {
                let cap = left.min(buffer.len() as u64) as usize;
                let n = sys::read(fd as u64, &mut buffer[..cap]);
                if n == -abi::EINTR { continue; }
                if n <= 0 || n as usize > cap { return Err("incomplete blob segment"); }
                hash.update(&buffer[..n as usize]);
                visit(&buffer[..n as usize])?;
                left -= n as u64;
            }
            if sys::read(fd as u64, &mut buffer[..1]) != 0 {
                return Err("blob segment has extra bytes");
            }
            Ok(())
        })();
        let _ = sys::close(fd as u64);
        result?;
        remaining -= length;
        index += 1;
    }
    if !exact_segment_count(dir, index)? || format!("sha256:{:x}", hash.finalize()) != digest {
        return Err("blob cache integrity failure".into());
    }
    Ok(())
}

/// Serialize publishers, stage under the same filesystem and publish only
/// after both the stream hash and a bounded re-read of disk bytes match.
/// This is atomic visibility, not a power-loss durability guarantee.
pub fn store<F>(digest: &str, size: u64, fill: F) -> Result<(), String>
where F: FnOnce(&mut SegmentSink<'_>) -> Result<(), String> {
    let hex = hex_digest(digest)?;
    if size > MAX_BLOB { return Err("blob exceeds cache size limit".into()); }
    require_directory(core_::DIR_IMAGENES)?;
    require_directory("/var/imagenes/.blob-cache")?;
    require_directory(CACHE)?;
    let dest = format!("{CACHE}/{hex}");
    let lock = sys::open("/var/imagenes/.blob-cache/lock", abi::O_WRONLY | abi::O_CREAT);
    if lock < 0 { return Err("cannot open blob cache lock".into()); }
    let result = (|| {
        if sys::flock(lock as u64, abi::LOCK_EX) < 0 {
            return Err("cannot lock blob cache".into());
        }
        let mut st = abi::Stat::default();
        if sys::lstat(&dest, &mut st) >= 0 {
            return verify_dir(&dest, digest, size);
        }
        let stage = format!("{CACHE}/.stage-{}", sys::getpid());
        if sys::mkdir(&stage) < 0 { return Err("cannot claim blob staging directory".into()); }
        let r = (|| {
            let mut sink = SegmentSink::new(&stage, size);
            fill(&mut sink)?;
            sink.finish(digest)?;
            verify_dir(&stage, digest, size)?;
            if sys::lstat(&dest, &mut st) >= 0 || sys::rename(&stage, &dest) < 0 {
                return Err("cannot publish verified blob".into());
            }
            Ok(())
        })();
        if r.is_err() { borrar_arbol(&stage); }
        r
    })();
    let _ = sys::close(lock as u64);
    result
}


/// Read small metadata only, using the same bounded segment and digest checks
/// as cache reuse. Do not expose partially verified bytes to callers.
pub fn read_metadata(digest: &str, size: u64) -> Result<Vec<u8>, String> {
    let hex = hex_digest(digest)?;
    if size > core_::oci_manifest::MAX_METADATA {
        return Err("metadata blob exceeds limit".into());
    }
    let dir = format!("{CACHE}/{hex}");
    let lock = sys::open("/var/imagenes/.blob-cache/lock", abi::O_WRONLY | abi::O_CREAT);
    if lock < 0 { return Err("cannot open blob cache lock".into()); }
    let result = (|| {
        if sys::flock(lock as u64, abi::LOCK_EX) < 0 {
            return Err("cannot lock blob cache".into());
        }
        let mut bytes = Vec::with_capacity(size as usize);
        visit_verified(&dir, digest, size, |part| {
            bytes.extend_from_slice(part);
            Ok(())
        })?;
        Ok(bytes)
    })();
    let _ = sys::close(lock as u64);
    result
}

/// A bounded pull reader for decompressors. One segment is open at a time.
/// The caller must check the complete stream digest before publishing output.
pub struct SegmentReader {
    dir: String,
    remaining: u64,
    index: u64,
    segment_left: u64,
    fd: Option<u64>,
}

impl SegmentReader {
    pub fn read(&mut self, buf: &mut [u8]) -> Result<usize, String> {
        if self.remaining == 0 || buf.is_empty() { return Ok(0); }
        if self.fd.is_none() {
            let path = segment_path(&self.dir, self.index);
            let length = self.remaining.min(SEGMENT as u64);
            let mut st = abi::Stat::default();
            if sys::lstat(&path, &mut st) < 0 || st.file_type != abi::FT_FILE || st.size != length {
                return Err("invalid cached segment".into());
            }
            let fd = sys::open(&path, abi::O_RDONLY);
            if fd < 0 { return Err("cannot open cached segment".into()); }
            self.fd = Some(fd as u64);
            if sys::fstat(fd as u64, &mut st) < 0 || st.file_type != abi::FT_FILE || st.size != length {
                return Err("invalid opened cached segment".into());
            }
            self.segment_left = length;
        }
        let fd = self.fd.ok_or("missing cached segment fd")?;
        let cap = self.segment_left.min(buf.len() as u64) as usize;
        let n = loop {
            let n = sys::read(fd, &mut buf[..cap]);
            if n == -abi::EINTR { continue; }
            if n <= 0 || n as usize > cap { return Err("truncated cached segment".into()); }
            break n as usize;
        };
        self.remaining -= n as u64;
        self.segment_left -= n as u64;
        if self.segment_left == 0 {
            let mut extra = [0];
            loop {
                let r = sys::read(fd, &mut extra);
                if r == -abi::EINTR { continue; }
                if r != 0 { return Err("extra cached segment bytes".into()); }
                break;
            }
            self.fd = None;
            if sys::close(fd) < 0 { return Err("cannot close cached segment".into()); }
            self.index += 1;
        }
        Ok(n)
    }
}
impl Drop for SegmentReader {
    fn drop(&mut self) {
        if let Some(fd) = self.fd.take() { let _ = sys::close(fd); }
    }
}

pub fn with_reader<T,F>(digest: &str, size: u64, consume: F) -> Result<T,String>
where F: FnOnce(&mut SegmentReader) -> Result<T,String> {
    let hex = hex_digest(digest)?;
    if size > MAX_BLOB { return Err("cached blob exceeds limit".into()); }
    let dir = format!("{CACHE}/{hex}");
    for parent in [core_::DIR_IMAGENES, "/var/imagenes/.blob-cache", CACHE, dir.as_str()] {
        let mut st = abi::Stat::default();
        if sys::lstat(parent,&mut st) < 0 || st.file_type != abi::FT_DIR {
            return Err("invalid cache directory".into());
        }
    }
    let lock = sys::open("/var/imagenes/.blob-cache/lock", abi::O_WRONLY | abi::O_CREAT);
    if lock < 0 { return Err("cannot open blob cache lock".into()); }
    let result = (|| {
        if sys::flock(lock as u64, abi::LOCK_EX) < 0 { return Err("cannot lock blob cache".into()); }
        let count = size.div_ceil(SEGMENT as u64);
        if !exact_segment_count(&dir,count)? { return Err("invalid segment count".into()); }
        let mut reader = SegmentReader { dir, remaining:size, index:0, segment_left:0, fd:None };
        let value = consume(&mut reader)?;
        if reader.remaining != 0 || reader.fd.is_some() {
            return Err("cached blob not fully consumed".into());
        }
        Ok(value)
    })();
    let _ = sys::close(lock as u64);
    result
}
