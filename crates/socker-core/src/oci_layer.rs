//! Streaming OCI layer validation. Callers must stage output and discard it
//! if any check fails; no unverified stream is suitable for publication.
use alloc::{format, string::String, vec};
use miniz_oxide::{DataFormat, MZFlush, MZStatus, inflate::stream::{inflate, InflateState}};
use sha2::{Digest, Sha256};
use crate::oci_manifest::{valid_digest, MAX_BLOB};

pub const MAX_EXPANDED: u64 = 2 * 1024 * 1024 * 1024;
const BUFFER: usize = 32 * 1024;
const MAX_HEADER: usize = 64 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Encoding { Tar, Gzip }

struct Crc32(u32);
const fn crc_table() -> [u32;256] {
    let mut t = [0;256];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u32;
        let mut bit = 0;
        while bit < 8 {
            c = if c & 1 != 0 { (c >> 1) ^ 0xedb88320 } else { c >> 1 };
            bit += 1;
        }
        t[i] = c;
        i += 1;
    }
    t
}
const CRC_TABLE: [u32;256] = crc_table();
impl Crc32 {
    fn new() -> Self { Self(!0) }
    fn update(&mut self, data: &[u8]) {
        for &b in data {
            self.0 = CRC_TABLE[((self.0 ^ b as u32) & 255) as usize] ^ (self.0 >> 8);
        }
    }
    fn value(&self) -> u32 { !self.0 }
}

struct Input<R> {
    read: R,
    left: u64,
    hash: Sha256,
}

impl<R: FnMut(&mut [u8]) -> Result<usize, String>> Input<R> {
    fn exact(&mut self, mut buf: &mut [u8]) -> Result<(), String> {
        if buf.len() as u64 > self.left { return Err("truncated layer".into()); }
        while !buf.is_empty() {
            let n = (self.read)(buf)?;
            if n == 0 || n > buf.len() { return Err("truncated layer".into()); }
            self.hash.update(&buf[..n]);
            self.left -= n as u64;
            buf = &mut buf[n..];
        }
        Ok(())
    }
    fn header_byte(&mut self, count: &mut usize, crc: &mut Crc32) -> Result<u8, String> {
        if *count >= MAX_HEADER { return Err("gzip header exceeds limit".into()); }
        let mut b = [0];
        self.exact(&mut b)?;
        *count += 1;
        crc.update(&b);
        Ok(b[0])
    }
    fn gzip_header(&mut self) -> Result<(), String> {
        let mut header = [0;10];
        self.exact(&mut header)?;
        let flags = header[3];
        if header[..3] != [0x1f, 0x8b, 8] || flags & 0xe0 != 0 {
            return Err("invalid gzip header".into());
        }
        let mut crc = Crc32::new();
        crc.update(&header);
        let mut count = 10;
        if flags & 4 != 0 {
            let lo = self.header_byte(&mut count, &mut crc)?;
            let hi = self.header_byte(&mut count, &mut crc)?;
            for _ in 0..u16::from_le_bytes([lo,hi]) {
                self.header_byte(&mut count, &mut crc)?;
            }
        }
        for flag in [8,16] {
            if flags & flag != 0 {
                while self.header_byte(&mut count, &mut crc)? != 0 {}
            }
        }
        if flags & 2 != 0 {
            let mut expected = [0;2];
            self.exact(&mut expected)?;
            if u16::from_le_bytes(expected) != crc.value() as u16 {
                return Err("gzip header CRC mismatch".into());
            }
        }
        Ok(())
    }
}

struct Output<W> {
    write: W,
    limit: u64,
    size: u64,
    hash: Sha256,
    crc: Crc32,
}
impl<W: FnMut(&[u8]) -> Result<(), String>> Output<W> {
    fn emit(&mut self, bytes: &[u8]) -> Result<(), String> {
        let next = self.size.checked_add(bytes.len() as u64).ok_or("expanded layer overflow")?;
        if next > self.limit { return Err("expanded layer exceeds limit".into()); }
        (self.write)(bytes)?;
        self.hash.update(bytes);
        self.crc.update(bytes);
        self.size = next;
        Ok(())
    }
}

/// Decode a single gzip member or raw tar, with bounded memory. Check the
/// complete compressed stream hash, uncompressed diff ID, gzip CRC and size.
/// The caller supplies the remaining aggregate image expansion budget.
pub fn decode<R,W>(
    encoding: Encoding, compressed_size: u64, compressed_digest: &str,
    diff_id: &str, expanded_limit: u64, read: R, write: W,
) -> Result<u64, String>
where R: FnMut(&mut [u8]) -> Result<usize, String>,
      W: FnMut(&[u8]) -> Result<(), String>,
{
    if compressed_size > MAX_BLOB || !valid_digest(compressed_digest)
        || !valid_digest(diff_id) || expanded_limit > MAX_EXPANDED {
        return Err("invalid layer limits or digest".into());
    }
    let mut input = Input { read, left: compressed_size, hash: Sha256::new() };
    let mut output = Output { write, limit: expanded_limit, size: 0,
        hash: Sha256::new(), crc: Crc32::new() };
    let mut source = vec![0;BUFFER];
    match encoding {
        Encoding::Tar => {
            while input.left > 0 {
                let n = input.left.min(BUFFER as u64) as usize;
                input.exact(&mut source[..n])?;
                output.emit(&source[..n])?;
            }
        }
        Encoding::Gzip => {
            input.gzip_header()?;
            if input.left < 8 { return Err("truncated gzip trailer".into()); }
            // Never give the raw DEFLATE decoder trailer bytes.
            let mut state = InflateState::new_boxed(DataFormat::Raw);
            let mut target = vec![0;BUFFER];
            let mut pos = 0;
            let mut end = 0;
            loop {
                if pos == end && input.left > 8 {
                    end = (input.left - 8).min(BUFFER as u64) as usize;
                    input.exact(&mut source[..end])?;
                    pos = 0;
                }
                let step = inflate(&mut state, &source[pos..end], &mut target, MZFlush::None);
                if step.bytes_consumed > end-pos || step.bytes_written > target.len() {
                    return Err("invalid inflate counters".into());
                }
                pos += step.bytes_consumed;
                let status = step.status.map_err(|_| "invalid or truncated DEFLATE stream")?;
                output.emit(&target[..step.bytes_written])?;
                if status == MZStatus::StreamEnd {
                    if pos != end || input.left != 8 {
                        return Err("extra data after DEFLATE member".into());
                    }
                    break;
                }
                if step.bytes_consumed == 0 && step.bytes_written == 0 {
                    return Err("incomplete DEFLATE stream".into());
                }
            }
            let mut trailer = [0;8];
            input.exact(&mut trailer)?;
            let crc = u32::from_le_bytes([trailer[0],trailer[1],trailer[2],trailer[3]]);
            let size = u32::from_le_bytes([trailer[4],trailer[5],trailer[6],trailer[7]]);
            if crc != output.crc.value() || size != output.size as u32 {
                return Err("gzip trailer CRC or size mismatch".into());
            }
        }
    }
    let mut extra = [0];
    if input.left != 0 || (input.read)(&mut extra)? != 0 {
        return Err("extra compressed layer data".into());
    }
    if format!("sha256:{:x}", input.hash.finalize()) != compressed_digest
        || format!("sha256:{:x}", output.hash.finalize()) != diff_id {
        return Err("layer digest or diff ID mismatch".into());
    }
    Ok(output.size)
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec::Vec;
    fn digest(bytes: &[u8]) -> String { format!("sha256:{:x}",Sha256::digest(bytes)) }
    fn gzip(bytes: &[u8]) -> Vec<u8> {
        let mut data = vec![31,139,8,0,0,0,0,0,0,255];
        data.extend(miniz_oxide::deflate::compress_to_vec(bytes,6));
        let mut crc = Crc32::new(); crc.update(bytes);
        data.extend(crc.value().to_le_bytes());
        data.extend((bytes.len() as u32).to_le_bytes());
        data
    }
    fn run(encoding: Encoding, input: &[u8], expected: &str, diff: &str, limit: u64) -> Result<Vec<u8>,String> {
        let mut pos = 0;
        let mut out = Vec::new();
        decode(encoding,input.len() as u64,expected,diff,limit,|buf| {
            let n = buf.len().min(input.len()-pos).min(7);
            buf[..n].copy_from_slice(&input[pos..pos+n]); pos+=n; Ok(n)
        },|bytes|{out.extend_from_slice(bytes); Ok(())})?;
        Ok(out)
    }
    #[test]
    fn streams_large_expansion_and_raw_tar() {
        let raw = vec![42; 256*1024+11];
        let gz = gzip(&raw);
        assert_eq!(run(Encoding::Gzip,&gz,&digest(&gz),&digest(&raw),MAX_EXPANDED).unwrap(),raw);
        assert_eq!(run(Encoding::Tar,&raw,&digest(&raw),&digest(&raw),MAX_EXPANDED).unwrap(),raw);
        assert!(run(Encoding::Gzip,&gz,&digest(&gz),&digest(&raw),100).is_err());
    }
    #[test]
    fn rejects_bad_digests_crc_truncation_and_trailing_members() {
        let raw = b"123456789";
        let gz = gzip(raw);
        let mut crc=Crc32::new();crc.update(raw);assert_eq!(crc.value(),0xcbf43926);
        assert!(run(Encoding::Gzip,&gz,&digest(b"x"),&digest(raw),100).is_err());
        assert!(run(Encoding::Gzip,&gz,&digest(&gz),&digest(b"x"),100).is_err());
        for mut bad in [gz[..gz.len()-1].to_vec(),[gz.clone(),gz.clone()].concat()] {
            assert!(run(Encoding::Gzip,&bad,&digest(&bad),&digest(raw),100).is_err());
            bad.clear();
        }
        let mut bad = gz.clone(); let n=bad.len();bad[n-8]^=1;
        assert!(run(Encoding::Gzip,&bad,&digest(&bad),&digest(raw),100).is_err());
    }
}
