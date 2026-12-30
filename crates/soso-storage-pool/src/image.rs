//! Bounded experimental metadata image. Not a commit protocol or production
//! format: the caller must establish trusted geometry and durable publication.
//! CRC32C detects accidental corruption, not malicious tampering.

use alloc::vec::Vec;
use crate::{Allocator, EncryptedTag, Extent, Policy, RegistryTag, Snapshot, VolumeSnapshot};

const MAGIC: &[u8; 8] = b"SOSPIMG1";
const VERSION: u32 = 1;
const REGISTRY_VERSION:u32=2;
const REGISTRY_FIELDS:usize=40;
const ENCRYPTED_VERSION:u32=3;
const ENCRYPTED_FIELDS:usize=56;
const HEADER: usize = 48;
const VOLUME: usize = 40;
const EXTENT: usize = 24;
const CHECKSUM: usize = 4;
/// Default slot capacity for backwards-compatible geometry.
pub const MAX_IMAGE_BYTES: usize = 1024 * 1024;
/// Historical values, not limits of the codec or provisioned pool.
pub const MAX_VOLUMES: usize = 1024;
pub const MAX_EXTENTS: usize = 32768;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ImageError {
    TooLarge,
    Invalid,
    Unsupported,
    Checksum,
    Geometry,
}

// Castagnoli reflected polynomial. Generate once at compile time, so
// encoding and decoding large maps need one table lookup per byte
// rather than eight polynomial steps. The wire checksum is unchanged.
const fn crc32c_table() -> [u32; 256] {
    let mut table = [0; 256];
    let mut i = 0;
    while i < table.len() {
        let mut crc = i as u32;
        let mut bit = 0;
        while bit < 8 {
            let mask = 0u32.wrapping_sub(crc & 1);
            crc = (crc >> 1) ^ (0x82f6_3b78 & mask);
            bit += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
}
static CRC32C_TABLE: [u32; 256] = crc32c_table();

fn crc32c_update(mut crc:u32,bytes:&[u8])->u32{
    for &byte in bytes{
        crc=(crc>>8)^CRC32C_TABLE[((crc^u32::from(byte))&0xff) as usize];
    }
    crc
}
pub(crate) fn crc32c(bytes:&[u8])->u32{!crc32c_update(!0u32,bytes)}

/// Serialize a canonical allocator snapshot with a nonzero generation.
/// A caller must still publish it atomically; successful encode is not a
/// durable commit. Refuse oversize metadata before constructing the snapshot.
pub fn encode(a: &Allocator, generation: u64) -> Result<Vec<u8>, ImageError> {
    encode_with_capacity(a,generation,MAX_IMAGE_BYTES)
}

/// Bound canonical metadata by the actual slot budget and the u32
/// fields of the existing format, not a fixed volume or extent count.
pub fn encoded_len(a:&Allocator,capacity:usize)->Result<usize,ImageError>{
    // Never silently erase a primary-only retention role in SOSPIMG1.
    if a.volumes.values().any(|v|v.encrypted.is_some_and(|t|t.role!=crate::EncryptedRole::Unclassified)){
        return Err(ImageError::Unsupported);
    }
    let volumes=a.volumes.len();
    u32::try_from(volumes).map_err(|_|ImageError::TooLarge)?;
    let volume_bytes=VOLUME+if a.volumes.values().any(|v|v.encrypted.is_some()){ENCRYPTED_FIELDS}else if a.volumes.values().any(|v|v.registry.is_some()){REGISTRY_FIELDS}else{0};
    let mut len=HEADER.checked_add(CHECKSUM)
        .and_then(|n|volumes.checked_mul(volume_bytes).and_then(|v|n.checked_add(v)))
        .ok_or(ImageError::TooLarge)?;
    for v in a.volumes.values(){
        u32::try_from(v.extents.len()).map_err(|_|ImageError::TooLarge)?;
        len=len.checked_add(v.extents.len().checked_mul(EXTENT).ok_or(ImageError::TooLarge)?)
            .ok_or(ImageError::TooLarge)?;
    }
    if len>capacity || u32::try_from(len).is_err(){return Err(ImageError::TooLarge);}
    Ok(len)
}

pub fn encode_with_capacity(a:&Allocator,generation:u64,capacity:usize)->Result<Vec<u8>,ImageError>{
    let len=encoded_len(a,capacity)?;
    let mut bytes=Vec::new();
    bytes.try_reserve_exact(len).map_err(|_|ImageError::TooLarge)?;
    encode_to(a,generation,capacity,|part|bytes.extend_from_slice(part))?;
    if bytes.len()!=len{return Err(ImageError::Invalid);}
    Ok(bytes)
}

/// Emit the exact existing SOSPIMG1 wire image (including CRC footer)
/// without allocating a contiguous payload or cloning any extent.
/// The sink is not an authority: only a complete successfully returned
/// image may be hashed, compared or published by its caller.
pub fn encode_to(a:&Allocator,generation:u64,capacity:usize,mut emit:impl FnMut(&[u8]))
    ->Result<(),ImageError>{
    if generation==0{return Err(ImageError::Invalid);}
    let len=encoded_len(a,capacity)?;
    let registry=a.volumes.values().any(|v|v.registry.is_some());
    let encrypted=a.volumes.values().any(|v|v.encrypted.is_some());
    if a.volumes.values().any(|v|v.registry.is_some_and(|t|t.birth>generation) ||
        v.encrypted.is_some_and(|t|t.birth>generation)){
        return Err(ImageError::Invalid);
    }
    let mut crc=!0u32;
    let mut output=|bytes:&[u8]|{crc=crc32c_update(crc,bytes);emit(bytes);};
    let mut header=[0u8;HEADER];
    header[..8].copy_from_slice(MAGIC);
    let version=if encrypted{ENCRYPTED_VERSION}else if registry{REGISTRY_VERSION}else{VERSION};
    header[8..12].copy_from_slice(&version.to_le_bytes());
    header[16..24].copy_from_slice(&generation.to_le_bytes());
    header[24..32].copy_from_slice(&a.start.to_le_bytes());
    header[32..40].copy_from_slice(&a.total.to_le_bytes());
    header[40..44].copy_from_slice(&(a.volumes.len() as u32).to_le_bytes());
    header[44..48].copy_from_slice(&(len as u32).to_le_bytes());
    output(&header);
    for (&id,v) in &a.volumes{
        let mut volume=[0u8;VOLUME+ENCRYPTED_FIELDS];
        for (index,n) in [id,v.capacity,v.policy.limit,v.policy.guarantee].into_iter().enumerate(){
            volume[index*8..index*8+8].copy_from_slice(&n.to_le_bytes());
        }
        volume[32..36].copy_from_slice(&(v.extents.len() as u32).to_le_bytes());
        let width=if encrypted{
            let (kind,owner,birth,floor)=if let Some(t)=v.encrypted{(2u64,t.owner,t.birth,t.floor)}
                else if let Some(t)=v.registry{(1,t.owner,t.birth,0)}else{(0,[0;32],0,0)};
            volume[40..48].copy_from_slice(&kind.to_le_bytes());
            volume[48..80].copy_from_slice(&owner);
            volume[80..88].copy_from_slice(&birth.to_le_bytes());
            volume[88..96].copy_from_slice(&floor.to_le_bytes());
            VOLUME+ENCRYPTED_FIELDS
        }else if registry{
            let tag=v.registry.unwrap_or(RegistryTag{owner:[0;32],birth:0});
            volume[40..72].copy_from_slice(&tag.owner);
            volume[72..80].copy_from_slice(&tag.birth.to_le_bytes());
            VOLUME+REGISTRY_FIELDS
        }else{VOLUME};
        output(&volume[..width]);
        for e in v.extents.values(){
            let mut extent=[0u8;EXTENT];
            extent[..8].copy_from_slice(&e.logical.to_le_bytes());
            extent[8..16].copy_from_slice(&e.physical.to_le_bytes());
            extent[16..24].copy_from_slice(&e.blocks.to_le_bytes());
            output(&extent);
        }
    }
    drop(output);
    emit(&(!crc).to_le_bytes());
    Ok(())
}

/// Compare canonical bytes without creating a second complete image.
pub(crate) fn matches_canonical(a:&Allocator,generation:u64,bytes:&[u8])->Result<bool,ImageError>{
    let mut pos=0usize;let mut equal=true;
    encode_to(a,generation,bytes.len(),|part|{
        let end=pos+part.len();
        if bytes.get(pos..end)!=Some(part){equal=false;}
        pos=end;
    })?;
    Ok(equal && pos==bytes.len())
}

struct Reader<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn take<const N: usize>(&mut self) -> Result<[u8; N], ImageError> {
        let end = self.pos.checked_add(N).ok_or(ImageError::Invalid)?;
        let result = self.bytes.get(self.pos..end).ok_or(ImageError::Invalid)?
            .try_into().map_err(|_| ImageError::Invalid)?;
        self.pos = end;
        Ok(result)
    }

    fn u32(&mut self) -> Result<u32, ImageError> {
        Ok(u32::from_le_bytes(self.take()?))
    }

    fn u64(&mut self) -> Result<u64, ImageError> {
        Ok(u64::from_le_bytes(self.take()?))
    }

    fn remaining(&self) -> usize {
        self.bytes.len() - self.pos
    }
}

/// Decode one exact image (no padding), bound all allocations and rebuild
/// the allocator. Trusted physical geometry comes from the caller, never
/// from the image. A valid checksum does not excuse invalid ownership.
pub fn decode(bytes: &[u8], start: u64, blocks: u64) -> Result<(u64, Allocator), ImageError> {
    decode_with_capacity(bytes,start,blocks,MAX_IMAGE_BYTES)
}

pub fn decode_with_capacity(bytes:&[u8],start:u64,blocks:u64,capacity:usize)
    ->Result<(u64,Allocator),ImageError>{
    if bytes.len()>capacity || u32::try_from(bytes.len()).is_err(){
        return Err(ImageError::TooLarge);
    }
    if bytes.len() < HEADER + CHECKSUM {
        return Err(ImageError::Invalid);
    }
    let (body, footer) = bytes.split_at(bytes.len() - CHECKSUM);
    let expected = u32::from_le_bytes(footer.try_into().map_err(|_| ImageError::Invalid)?);
    if crc32c(body) != expected {
        return Err(ImageError::Checksum);
    }
    let mut r = Reader { bytes: body, pos: 0 };
    if &r.take::<8>()? != MAGIC {
        return Err(ImageError::Invalid);
    }
    let version=r.u32()?;
    if !matches!(version,VERSION|REGISTRY_VERSION|ENCRYPTED_VERSION) || r.u32()? != 0 {
        return Err(ImageError::Unsupported);
    }
    let volume_bytes=VOLUME+if version==ENCRYPTED_VERSION{ENCRYPTED_FIELDS}else if version==REGISTRY_VERSION{REGISTRY_FIELDS}else{0};
    let generation = r.u64()?;
    if generation == 0 {
        return Err(ImageError::Invalid);
    }
    if r.u64()? != start || r.u64()? != blocks {
        return Err(ImageError::Geometry);
    }
    let count = r.u32()? as usize;
    if r.u32()? as usize != bytes.len() {
        return Err(ImageError::Invalid);
    }
    if count > capacity.saturating_sub(HEADER+CHECKSUM)/volume_bytes {
        return Err(ImageError::TooLarge);
    }
    if count > r.remaining() / volume_bytes {
        return Err(ImageError::Invalid);
    }
    let mut volumes=Vec::new();
    volumes.try_reserve_exact(count).map_err(|_|ImageError::TooLarge)?;
    let mut prev_id = 0;
    let mut total_extents = 0usize;
    for i in 0..count {
        let id = r.u64()?;
        if id <= prev_id {
            return Err(ImageError::Invalid);
        }
        prev_id = id;
        let volume_capacity = r.u64()?;
        let limit = r.u64()?;
        let guarantee = r.u64()?;
        let n = r.u32()? as usize;
        if r.u32()? != 0 {
            return Err(ImageError::Unsupported);
        }
        total_extents = total_extents.checked_add(n).ok_or(ImageError::TooLarge)?;
        if total_extents > capacity.saturating_sub(HEADER+CHECKSUM)/EXTENT {
            return Err(ImageError::TooLarge);
        }
        let (registry,encrypted)=if version==ENCRYPTED_VERSION{
            let kind=r.u64()?;let owner=r.take::<32>()?;let birth=r.u64()?;let floor=r.u64()?;
            match kind{
                0 if owner==[0;32] && birth==0 && floor==0=>(None,None),
                1 if owner!=[0;32] && birth!=0 && birth<=generation && floor==0=>(Some(RegistryTag{owner,birth}),None),
                2 if owner!=[0;32] && birth!=0 && birth<=generation=>(None,Some(EncryptedTag{owner,birth,floor,role:crate::EncryptedRole::Unclassified})),
                _=>return Err(ImageError::Invalid),
            }
        }else if version==REGISTRY_VERSION{
            let owner=r.take::<32>()?;let birth=r.u64()?;
            if owner==[0;32] && birth==0{(None,None)}
            else if owner!=[0;32] && birth!=0 && birth<=generation{(Some(RegistryTag{owner,birth}),None)}
            else{return Err(ImageError::Invalid);}
        }else{(None,None)};
        let remaining_headers = (count - i - 1) * volume_bytes;
        if r.remaining() < remaining_headers
            || n > (r.remaining() - remaining_headers) / EXTENT
        {
            return Err(ImageError::Invalid);
        }
        let mut extents=Vec::new();
        extents.try_reserve_exact(n).map_err(|_|ImageError::TooLarge)?;
        let mut last_end = 0;
        for _ in 0..n {
            let logical = r.u64()?;
            let physical = r.u64()?;
            let blocks = r.u64()?;
            if blocks == 0 || logical < last_end {
                return Err(ImageError::Invalid);
            }
            last_end = logical.checked_add(blocks).ok_or(ImageError::Invalid)?;
            extents.push(Extent { logical, physical, blocks });
        }
        volumes.push(VolumeSnapshot {
            id, capacity: volume_capacity, policy: Policy { limit, guarantee }, extents, registry, encrypted,
        });
    }
    if r.remaining()!=0 || (version==REGISTRY_VERSION &&
        !volumes.iter().any(|v|v.registry.is_some())) || (version==ENCRYPTED_VERSION && !volumes.iter().any(|v|v.encrypted.is_some())){
        return Err(ImageError::Invalid);
    }
    let image = Snapshot { start, blocks, volumes };
    let a = Allocator::restore(start, blocks, &image).map_err(|_| ImageError::Invalid)?;
    Ok((generation, a))
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    // Independent pre-streaming encoder to protect all existing wire bytes.
    fn put_u32(buf:&mut Vec<u8>,x:u32){buf.extend_from_slice(&x.to_le_bytes());}
    fn put_u64(buf:&mut Vec<u8>,x:u64){buf.extend_from_slice(&x.to_le_bytes());}
fn legacy_encode(a:&Allocator,generation:u64,capacity:usize)->Result<Vec<u8>,ImageError>{
    if generation==0{return Err(ImageError::Invalid);}
    let volume_count=a.volumes.len();
    let len=encoded_len(a,capacity)?;
    let mut buf=Vec::new();
    buf.try_reserve_exact(len).map_err(|_|ImageError::TooLarge)?;
    buf.extend_from_slice(MAGIC);
    let registry=a.volumes.values().any(|v|v.registry.is_some());
    let encrypted=a.volumes.values().any(|v|v.encrypted.is_some());
    if a.volumes.values().any(|v|v.registry.is_some_and(|t|t.birth>generation) || v.encrypted.is_some_and(|t|t.birth>generation)){
        return Err(ImageError::Invalid);
    }
    put_u32(&mut buf, if encrypted{ENCRYPTED_VERSION}else if registry{REGISTRY_VERSION}else{VERSION});
    put_u32(&mut buf, 0); // required features
    put_u64(&mut buf, generation);
    put_u64(&mut buf, a.start);
    put_u64(&mut buf, a.total);
    put_u32(&mut buf, volume_count as u32);
    put_u32(&mut buf, len as u32);
    for (&id, v) in &a.volumes {
        put_u64(&mut buf, id);
        put_u64(&mut buf, v.capacity);
        put_u64(&mut buf, v.policy.limit);
        put_u64(&mut buf, v.policy.guarantee);
        put_u32(&mut buf, v.extents.len() as u32);
        put_u32(&mut buf, 0); // reserved
        if encrypted{
            let (kind,owner,birth,floor)=if let Some(t)=v.encrypted{(2u64,t.owner,t.birth,t.floor)}else if let Some(t)=v.registry{(1,t.owner,t.birth,0)}else{(0,[0;32],0,0)};
            put_u64(&mut buf,kind);buf.extend_from_slice(&owner);put_u64(&mut buf,birth);put_u64(&mut buf,floor);
        }else if registry{
            let tag=v.registry.unwrap_or(RegistryTag{owner:[0;32],birth:0});
            buf.extend_from_slice(&tag.owner);put_u64(&mut buf,tag.birth);
        }
        for e in v.extents.values() {
            put_u64(&mut buf, e.logical);
            put_u64(&mut buf, e.physical);
            put_u64(&mut buf, e.blocks);
        }
    }
    let crc = crc32c(&buf);
    put_u32(&mut buf, crc);
    Ok(buf)
}

    #[test]
    fn streaming_image_matches_legacy_in_all_wire_profiles(){
        let mut a=sample();
        for profile in 0..3{
            if profile==1{
                a.create_volume(3,1).unwrap();a.allocate(3,0,1,1).unwrap();
                a.mark_registry(3,RegistryTag{owner:[7;32],birth:2}).unwrap();
            }
            if profile==2{
                a.create_volume(4,20).unwrap();
                a.set_policy(4,Policy{limit:20,guarantee:2}).unwrap();
                a.mark_encrypted(4,EncryptedTag{owner:[8;32],birth:3,floor:2,role:crate::EncryptedRole::Unclassified}).unwrap();
            }
            let generation=4;
            let old=legacy_encode(&a,generation,usize::MAX).unwrap();
            let mut streamed=Vec::new();
            encode_to(&a,generation,old.len(),|chunk|streamed.extend_from_slice(chunk)).unwrap();
            assert_eq!(streamed,old);
            assert!(matches_canonical(&a,generation,&old).unwrap());
            assert!(encode_to(&a,generation,old.len()-1,|_|panic!("oversize emission")).is_err());
            let mut bad=old.clone();bad[0]^=1;
            assert!(!matches_canonical(&a,generation,&bad).unwrap());
        }
    }

    fn sample() -> Allocator {
        let mut a = Allocator::new(8, 100).unwrap();
        a.create_volume(1, 200).unwrap();
        a.create_volume(2, 200).unwrap();
        a.set_policy(1, Policy { limit: 90, guarantee: 40 }).unwrap();
        a.allocate(1, 20, 10, 16).unwrap();
        a.allocate(2, 0, 20, 1).unwrap();
        a
    }

    fn repair_crc(bytes: &mut [u8]) {
        let end = bytes.len() - CHECKSUM;
        let crc = crc32c(&bytes[..end]);
        bytes[end..].copy_from_slice(&crc.to_le_bytes());
    }

    #[test]
    fn crc_table_matches_bitwise_for_every_prefix() {
        fn bitwise(bytes: &[u8]) -> u32 {
            let mut crc = !0u32;
            for &byte in bytes {
                crc ^= u32::from(byte);
                for _ in 0..8 {
                    let mask = 0u32.wrapping_sub(crc & 1);
                    crc = (crc >> 1) ^ (0x82f6_3b78 & mask);
                }
            }
            !crc
        }
        let bytes: Vec<u8> = (0..4096).map(|i| (i ^ (i >> 5)) as u8).collect();
        for n in 0..=256 {
            assert_eq!(crc32c(&bytes[..n]), bitwise(&bytes[..n]));
        }
        assert_eq!(crc32c(&bytes), bitwise(&bytes));
        assert_eq!(crc32c(&[]), 0);
    }

    #[test]
    fn crc_reference_vector() {
        assert_eq!(crc32c(b"123456789"), 0xe306_9283);
    }

    #[test]
    fn registry_tag_v2_roundtrip_and_rejects_relabelled_or_future_birth(){
        let mut a=Allocator::new(8,100).unwrap();
        a.create_volume(1,2).unwrap();
        a.allocate(1,0,2,1).unwrap();
        a.mark_registry(1,RegistryTag{owner:[7;32],birth:2}).unwrap();
        assert!(encode(&a,1).is_err());
        let bytes=encode(&a,2).unwrap();
        assert_eq!(&bytes[8..12],&REGISTRY_VERSION.to_le_bytes());
        let (_,roundtrip)=decode(&bytes,8,100).unwrap();
        assert_eq!(roundtrip.snapshot(),a.snapshot());
        assert_eq!(encode(&roundtrip,2).unwrap(),bytes);
        let mut bad=bytes.clone();
        bad[HEADER+VOLUME..HEADER+VOLUME+32].fill(0);
        repair_crc(&mut bad);
        assert!(decode(&bad,8,100).is_err());
        let mut bad=bytes.clone();
        bad[HEADER+VOLUME+32..HEADER+VOLUME+40].copy_from_slice(&3u64.to_le_bytes());
        repair_crc(&mut bad);
        assert!(decode(&bad,8,100).is_err());
        let mut bad=bytes.clone();
        bad[HEADER+VOLUME..HEADER+VOLUME+REGISTRY_FIELDS].fill(0);
        repair_crc(&mut bad);
        assert!(decode(&bad,8,100).is_err());
        a.create_volume(2,1).unwrap();
        a.allocate(2,0,1,1).unwrap();
        assert!(a.mark_registry(2,RegistryTag{owner:[8;32],birth:2}).is_err());
    }

    #[test]
    fn canonical_roundtrip() {
        let a = sample();
        let image = encode(&a, 42).unwrap();
        let (generation, restored) = decode(&image, 8, 100).unwrap();
        assert_eq!(generation, 42);
        assert_eq!(restored.snapshot(), a.snapshot());
        assert_eq!(encode(&restored, generation).unwrap(), image);
        assert!(matches!(encode(&a, 0), Err(ImageError::Invalid)));
    }

    #[test]
    fn provisioned_codec_exceeds_old_extent_and_byte_limits(){
        let count=45_000u64;
        let mut a=Allocator::new(8,count+1).unwrap();
        a.create_volume(1,count*2).unwrap();
        // Nonadjacent logical offsets keep separate extents.
        for n in 0..count{a.allocate(1,n*2,1,1).unwrap();}
        assert!(encode(&a,1).is_err());
        let capacity=2*MAX_IMAGE_BYTES;
        let bytes=encode_with_capacity(&a,1,capacity).unwrap();
        assert!(bytes.len()>MAX_IMAGE_BYTES);
        let (generation,restored)=decode_with_capacity(&bytes,8,count+1,capacity).unwrap();
        assert_eq!(generation,1);
        assert_eq!(restored.snapshot(),a.snapshot());
        assert_eq!(restored.translate(1,2*(count-1)).unwrap(),Some(8+count-1));
        assert!(matches!(decode_with_capacity(&bytes,8,count+1,bytes.len()-1),Err(ImageError::TooLarge)));
    }

    #[test]
    fn corrupt_truncated_oversize_and_wrong_geometry() {
        let image = encode(&sample(), 1).unwrap();
        for n in 0..image.len() {
            assert!(decode(&image[..n], 8, 100).is_err());
        }
        let mut damaged = image.clone();
        damaged[20] ^= 1;
        assert!(matches!(decode(&damaged, 8, 100), Err(ImageError::Checksum)));
        assert!(matches!(decode(&image, 9, 100), Err(ImageError::Geometry)));
        assert!(matches!(decode(&vec![0; MAX_IMAGE_BYTES + 1], 8, 100), Err(ImageError::TooLarge)));
    }

    #[test]
    fn valid_crc_does_not_bypass_bounds_or_ownership() {
        let image = encode(&sample(), 1).unwrap();
        let mut bad = image.clone();
        bad[12..16].copy_from_slice(&1u32.to_le_bytes());
        repair_crc(&mut bad);
        assert!(matches!(decode(&bad, 8, 100), Err(ImageError::Unsupported)));
        let mut bad = image.clone();
        bad[40..44].copy_from_slice(&u32::MAX.to_le_bytes());
        repair_crc(&mut bad);
        assert!(matches!(decode(&bad, 8, 100), Err(ImageError::TooLarge)));
        let mut bad = image.clone();
        let second_physical = HEADER + VOLUME + EXTENT + VOLUME + 8;
        bad[second_physical..second_physical + 8].copy_from_slice(&16u64.to_le_bytes());
        repair_crc(&mut bad);
        assert!(matches!(decode(&bad, 8, 100), Err(ImageError::Invalid)));
        let mut bad = image.clone();
        let extent_count = HEADER + 32;
        bad[extent_count..extent_count + 4].copy_from_slice(&u32::MAX.to_le_bytes());
        repair_crc(&mut bad);
        assert!(matches!(decode(&bad, 8, 100), Err(ImageError::TooLarge)));
    }
}
