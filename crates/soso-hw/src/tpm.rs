//! TPM 2.0 discovery and polled TIS/FIFO transport. No authorization,
//! provisioning, PCR changes or NV writes are performed by the probe.
//! CRB is identified separately and must not be accessed as FIFO.
//! References: TCG ACPI 1.50, TPM 2.0 Library and PC Client PTP.

pub const FIFO_FIXED_BASE:u64=0xfed4_0000;
pub const LOCALITY_BYTES:u64=4096;
const ACCESS:u16=0;
const STS:u16=0x18;
const FIFO:u16=0x24;
const DID_VID:u16=0xf00;
const ACCESS_VALID:u8=0x80;
const ACTIVE:u8=0x20;
const REQUEST_USE:u8=0x02;
const VALID:u8=0x80;
const READY:u8=0x40;
const GO:u8=0x20;
const DATA:u8=0x10;
const EXPECT:u8=0x08;
const HEADER:usize=10;
pub const MAX_MESSAGE:usize=4096;

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum Error { Malformed, Unsupported, Absent, Timeout, Protocol, ResponseTooLarge, Tpm(u32) }

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum Interface { Fifo{base:u64}, Crb{control:u64}, Unsupported{method:u32} }

/// Parse a complete ACPI TPM2 table, including its length and checksum.
/// No physical access is performed here. ACPI start methods requiring
/// firmware callbacks are deliberately not treated as ordinary MMIO.
pub fn discover(table:&[u8])->Result<Interface,Error>{
    if table.len()<52 || &table[..4]!=b"TPM2" ||
        u32::from_le_bytes(table[4..8].try_into().unwrap()) as usize!=table.len() ||
        table.iter().fold(0u8,|sum,&v|sum.wrapping_add(v))!=0 {
        return Err(Error::Malformed);
    }
    let base=u64::from_le_bytes(table[40..48].try_into().unwrap());
    let method=u32::from_le_bytes(table[48..52].try_into().unwrap());
    match method {
        6=>{
            let base=if base==0 {FIFO_FIXED_BASE}else{base};
            if base%LOCALITY_BYTES!=0 || base.checked_add(LOCALITY_BYTES).is_none(){
                return Err(Error::Malformed);
            }
            Ok(Interface::Fifo{base})
        }
        7=>{
            if base==0 || base%4!=0 || base.checked_add(0x40).is_none(){return Err(Error::Malformed);}
            Ok(Interface::Crb{control:base})
        }
        method=>Ok(Interface::Unsupported{method}),
    }
}

/// Read-only TPM2_GetCapability(TPM_CAP_TPM_PROPERTIES, TPM_PT_FAMILY_INDICATOR, 1).
pub const GET_FAMILY:[u8;22]=[
    0x80,0x01, 0,0,0,22, 0,0,1,0x7a,
    0,0,0,6, 0,0,1,0, 0,0,0,1,
];

fn message_len(buf:&[u8])->Result<usize,Error>{
    if buf.len()<HEADER || !matches!(u16::from_be_bytes([buf[0],buf[1]]),0x8001|0x8002){
        return Err(Error::Malformed);
    }
    let n=u32::from_be_bytes(buf[2..6].try_into().unwrap()) as usize;
    if !(HEADER..=MAX_MESSAGE).contains(&n){return Err(Error::Malformed);}
    Ok(n)
}

pub fn verify_family(response:&[u8])->Result<(),Error>{
    if message_len(response)?!=response.len(){return Err(Error::Malformed);}
    let rc=u32::from_be_bytes(response[6..10].try_into().unwrap());
    if rc!=0{return Err(Error::Tpm(rc));}
    if response.len()!=27 || response[..2]!=[0x80,1] ||
        response[10]>1 || response[11..15]!=[0,0,0,6] ||
        response[15..19]!=[0,0,0,1] || response[19..23]!=[0,0,1,0] {
        return Err(Error::Protocol);
    }
    if response[23..27]!=*b"2.0\0"{return Err(Error::Unsupported);}
    Ok(())
}

/// The kernel owns an exclusively mapped locality-zero register window.
/// Polling is bounded by both an absolute monotonic deadline and a count.
pub trait FifoIo {
    fn read8(&mut self,reg:u16)->u8;
    fn read32(&mut self,reg:u16)->u32;
    fn write8(&mut self,reg:u16,value:u8);
    fn now_us(&self)->u64;
    fn pause(&mut self);
}
struct Budget {deadline:u64,polls:u32}
impl Budget {
    fn step(&mut self,io:&mut impl FifoIo)->Result<(),Error>{
        if self.polls==0 || io.now_us()>=self.deadline{return Err(Error::Timeout);}
        self.polls-=1;
        Ok(())
    }
}
fn access(io:&mut impl FifoIo,b:&mut Budget,mask:u8)->Result<(),Error>{
    loop {
        b.step(io)?;
        let value=io.read8(ACCESS);
        if value==0xff{return Err(Error::Absent);}
        if value&mask==mask{return Ok(());}
        io.pause();
    }
}
fn status(io:&mut impl FifoIo,b:&mut Budget,set:u8,clear:u8,burst:bool)->Result<u32,Error>{
    loop {
        b.step(io)?;
        if io.read8(ACCESS)&(ACTIVE|ACCESS_VALID)!=(ACTIVE|ACCESS_VALID){return Err(Error::Protocol);}
        let s=io.read32(STS);
        if s==u32::MAX{return Err(Error::Absent);}
        if (s as u8)&set==set && (s as u8)&clear==0 &&
            (!burst || (s>>8)&0xffff!=0){return Ok(s);}
        io.pause();
    }
}
fn read_bytes(io:&mut impl FifoIo,b:&mut Budget,out:&mut [u8])->Result<(),Error>{
    let mut at=0;
    while at<out.len(){
        let s=status(io,b,VALID|DATA,0,true)?;
        let count=(((s>>8)&0xffff) as usize).min(out.len()-at);
        for byte in &mut out[at..at+count]{*byte=io.read8(FIFO);}
        at+=count;
    }
    Ok(())
}
fn exchange(io:&mut impl FifoIo,b:&mut Budget,command:&[u8],out:&mut [u8])->Result<usize,Error>{
    io.write8(STS,READY);
    status(io,b,VALID|READY,0,false)?;
    // Send all but the last byte, observing the TPM's EXPECT handshake.
    let mut at=0;
    let last=command.len()-1;
    while at<last {
        let s=status(io,b,VALID,0,true)?;
        let count=(((s>>8)&0xffff) as usize).min(last-at);
        for &byte in &command[at..at+count]{io.write8(FIFO,byte);}
        at+=count;
        let s=status(io,b,VALID,0,false)?;
        if s as u8&EXPECT==0{return Err(Error::Protocol);}
    }
    status(io,b,VALID|EXPECT,0,true)?;
    io.write8(FIFO,command[last]);
    let s=status(io,b,VALID,0,false)?;
    if s as u8&EXPECT!=0{return Err(Error::Protocol);}
    io.write8(STS,GO);
    read_bytes(io,b,&mut out[..HEADER])?;
    let n=message_len(&out[..HEADER])?;
    if n>out.len(){return Err(Error::ResponseTooLarge);}
    read_bytes(io,b,&mut out[HEADER..n])?;
    let s=status(io,b,VALID,0,false)?;
    if s as u8&DATA!=0{return Err(Error::Protocol);}
    Ok(n)
}

/// Execute a single command with exclusive locality 0. No automatic retry
/// after GO: a timeout could mean the command already executed.
/// A caller must fence further mutating commands after an ambiguous error.
pub fn transmit(io:&mut impl FifoIo,command:&[u8],out:&mut [u8],timeout_us:u64,max_polls:u32)
    ->Result<usize,Error>{
    if message_len(command)?!=command.len() || out.len()<HEADER{return Err(Error::Malformed);}
    let id=io.read32(DID_VID);
    if id==0 || id==u32::MAX{return Err(Error::Absent);}
    let mut b=Budget{deadline:io.now_us().saturating_add(timeout_us),polls:max_polls};
    access(io,&mut b,ACCESS_VALID)?;
    // Do not steal a locality already held by firmware or another driver.
    if io.read8(ACCESS)&ACTIVE!=0{return Err(Error::Protocol);}
    io.write8(ACCESS,REQUEST_USE);
    let result=access(io,&mut b,ACCESS_VALID|ACTIVE)
        .and_then(|_|exchange(io,&mut b,command,out));
    if io.read8(ACCESS)&(ACCESS_VALID|ACTIVE)==(ACCESS_VALID|ACTIVE){
        // Abort/return ready and relinquish only our requested locality.
        io.write8(STS,READY);
        io.write8(ACCESS,ACTIVE);
    }
    result
}
