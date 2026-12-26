//! TPM 2.0 NV wire codec. No index is defined, written or removed here.
//! The public area and Name identify an NV definition, not the physical
//! TPM or the freshness of its data. A trusted provisioning manifest
//! must pin the expected definition and device separately.
use super::{Error,HEADER,message_len};

pub const SHA256:u16=0x000b;
pub const AUTHREAD:u32=1<<18;
pub const WRITTEN:u32=1<<29;
pub const READLOCKED:u32=1<<28;
pub const POLICYWRITE:u32=1<<3;
pub const WRITEALL:u32=1<<12;
pub const POLICY_DELETE:u32=1<<10;
pub const PLATFORMCREATE:u32=1<<30;
pub const ORDERLY:u32=1<<26;
pub const CLEAR_STCLEAR:u32=1<<27;
pub const TYPE_MASK:u32=0xf0;
pub const COUNTER:u32=0x10;
pub const MAX_READ:usize=1024;
const NV_READ_PUBLIC:u32=0x169;
const NV_READ:u32=0x14e;
const RS_PW:u32=0x40000009;

fn index_ok(index:u32)->bool {index>>24==1}
fn header(out:&mut [u8],tag:u16,cc:u32){
    let len=out.len() as u32;
    out[..2].copy_from_slice(&tag.to_be_bytes());
    out[2..6].copy_from_slice(&len.to_be_bytes());
    out[6..10].copy_from_slice(&cc.to_be_bytes());
}
fn success(response:&[u8],tag:u16)->Result<&[u8],Error>{
    if message_len(response)?!=response.len(){return Err(Error::Malformed);}
    let rc=u32::from_be_bytes(response[6..10].try_into().unwrap());
    if rc!=0 {
        if response.len()!=HEADER || response[..2]!=[0x80,1] {return Err(Error::Malformed);}
        return Err(Error::Tpm(rc));
    }
    if response[..2]!=tag.to_be_bytes(){return Err(Error::Protocol);}
    Ok(&response[HEADER..])
}
fn take<'a>(input:&mut &'a [u8],n:usize)->Result<&'a [u8],Error>{
    let bytes=input.get(..n).ok_or(Error::Malformed)?;
    *input=&input[n..];
    Ok(bytes)
}
fn u16be(input:&mut &[u8])->Result<u16,Error>{
    Ok(u16::from_be_bytes(take(input,2)?.try_into().unwrap()))
}
fn u32be(input:&mut &[u8])->Result<u32,Error>{
    Ok(u32::from_be_bytes(take(input,4)?.try_into().unwrap()))
}
fn blob<'a>(input:&mut &'a [u8])->Result<&'a [u8],Error>{
    let len=usize::from(u16be(input)?);
    take(input,len)
}

pub fn read_public_command(index:u32)->Result<[u8;14],Error>{
    if !index_ok(index){return Err(Error::Malformed);}
    let mut out=[0;14];
    header(&mut out,0x8001,NV_READ_PUBLIC);
    out[10..].copy_from_slice(&index.to_be_bytes());
    Ok(out)
}

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct NvPublic<'a>{
    pub index:u32,
    pub attributes:u32,
    pub policy:&'a [u8],
    pub data_size:u16,
    pub name:[u8;34],
}

/// Decode TPM2B_NV_PUBLIC and verify the SHA-256 Name over the exact
/// TPMS_NV_PUBLIC bytes (without the outer TPM2B length).
/// The hash callback must be trusted SHA-256. No implicit alternative
/// algorithm or unknown trailing fields are accepted.
pub fn parse_read_public<'a>(response:&'a [u8],expected_index:u32,
    sha256:impl FnOnce(&[u8])->[u8;32])->Result<NvPublic<'a>,Error>{
    if !index_ok(expected_index){return Err(Error::Malformed);}
    let mut params=success(response,0x8001)?;
    let raw=blob(&mut params)?;
    let name=blob(&mut params)?;
    if !params.is_empty() || name.len()!=34 || name[..2]!=SHA256.to_be_bytes(){
        return Err(Error::Protocol);
    }
    let mut public=raw;
    let index=u32be(&mut public)?;
    let alg=u16be(&mut public)?;
    let attributes=u32be(&mut public)?;
    let policy=blob(&mut public)?;
    let data_size=u16be(&mut public)?;
    if index!=expected_index || alg!=SHA256 || !public.is_empty() ||
        !matches!(policy.len(),0|32) || data_size==0 || name[2..]!=sha256(raw){
        return Err(Error::Protocol);
    }
    Ok(NvPublic{index,attributes,policy,data_size,name:name.try_into().unwrap()})
}

/// Strict comparison to an independently provisioned definition.
/// Dynamic flags are deliberately not masked: a locked, unwritten or
/// replaced definition must be evaluated by the trusted caller.
pub fn verify_definition(public:&NvPublic<'_>,expected_name:&[u8;34],
    expected_attributes:u32,expected_size:u16,expected_policy:&[u8])->Result<(),Error>{
    if public.name!=*expected_name || public.attributes!=expected_attributes ||
        public.data_size!=expected_size || public.policy!=expected_policy ||
        public.attributes&WRITTEN==0 || public.attributes&READLOCKED!=0 {
        return Err(Error::Protocol);
    }
    Ok(())
}

/// Diagnostic only: a deliberately public AUTHREAD index provisioned
/// with an empty authValue. This password session supplies no response
/// authentication and must NOT be used as the production trust anchor.
/// Never send a secret, owner password or hierarchy authorization here.
pub fn read_public_data_command(public:&NvPublic<'_>,offset:u16,size:u16)->Result<[u8;35],Error>{
    if !index_ok(public.index) || public.attributes&AUTHREAD==0 ||
        public.attributes&WRITTEN==0 || public.attributes&READLOCKED!=0 ||
        size==0 || usize::from(size)>MAX_READ ||
        offset.checked_add(size).is_none_or(|end|end>public.data_size) {
        return Err(Error::Protocol);
    }
    let mut out=[0;35];
    header(&mut out,0x8002,NV_READ);
    out[10..14].copy_from_slice(&public.index.to_be_bytes());
    out[14..18].copy_from_slice(&public.index.to_be_bytes());
    out[18..22].copy_from_slice(&9u32.to_be_bytes());
    out[22..26].copy_from_slice(&RS_PW.to_be_bytes());
    // nonce size=0, attributes=0, password size=0.
    out[31..33].copy_from_slice(&size.to_be_bytes());
    out[33..35].copy_from_slice(&offset.to_be_bytes());
    Ok(out)
}

/// Only accept the exact requested bytes and an empty password-session
/// response. This is diagnostic data, NOT authenticated NV content.
pub fn parse_public_data(response:&[u8],requested:u16)->Result<&[u8],Error>{
    if requested==0 || usize::from(requested)>MAX_READ{return Err(Error::Malformed);}
    let mut body=success(response,0x8002)?;
    let len=u32be(&mut body)? as usize;
    let mut params=take(&mut body,len)?;
    let data=blob(&mut params)?;
    if !params.is_empty() || data.len()!=usize::from(requested) ||
        body.len()!=5 || body[..2]!=[0,0] || body[2]&!1!=0 || body[3..]!=[0,0] {
        return Err(Error::Protocol);
    }
    Ok(data)
}
