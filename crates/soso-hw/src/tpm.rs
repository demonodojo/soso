//! TPM 2.0 discovery and polled TIS/FIFO transport. No authorization,
//! provisioning, PCR changes or NV writes are performed by the probe.
//! CRB is identified separately and must not be accessed as FIFO.
//! References: TCG ACPI 1.50, TPM 2.0 Library and PC Client PTP.

pub mod crb;
pub mod nv;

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
    // VALID only qualifies EXPECT and DATA: a TPM may be ready without it.
    status(io,b,READY,0,false)?;
    // Send all but the last byte, observing the TPM's EXPECT handshake.
    let mut at=0;
    let last=command.len()-1;
    while at<last {
        let s=status(io,b,if at==0{0}else{VALID},0,true)?;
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
    // The firmware may leave locality 0 active when it hands over the machine.
    // From then on it belongs to the system, and the caller is its only user:
    // adopt it, abort whatever it was doing and release it at the end.
    if io.read8(ACCESS)&ACTIVE==0{io.write8(ACCESS,REQUEST_USE);}
    let result=access(io,&mut b,ACCESS_VALID|ACTIVE)
        .and_then(|_|exchange(io,&mut b,command,out));
    let a=io.read8(ACCESS);
    if a!=0xff && a&(ACCESS_VALID|ACTIVE)==(ACCESS_VALID|ACTIVE){
        // Abort/return ready and relinquish only our requested locality.
        io.write8(STS,READY);
        io.write8(ACCESS,ACTIVE);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    const RESPONSE:[u8;27]=[
        0x80,1,0,0,0,27,0,0,0,0,0,0,0,0,6,0,0,0,1,0,0,1,0,b'2',b'.',b'0',0,
    ];
    fn table(method:u32,base:u64)->[u8;52] {
        let mut t=[0;52];
        t[..4].copy_from_slice(b"TPM2");
        t[4..8].copy_from_slice(&52u32.to_le_bytes());
        t[40..48].copy_from_slice(&base.to_le_bytes());
        t[48..52].copy_from_slice(&method.to_le_bytes());
        t[9]=0u8.wrapping_sub(t.iter().fold(0u8,|s,&v|s.wrapping_add(v)));
        t
    }
    #[test]
    fn discovery_rejects_bad_tables_and_distinguishes_interfaces(){
        assert_eq!(discover(&table(6,0)),Ok(Interface::Fifo{base:FIFO_FIXED_BASE}));
        assert_eq!(discover(&table(6,0xfed5_0000)),Ok(Interface::Fifo{base:0xfed5_0000}));
        assert_eq!(discover(&table(7,0xfed4_0040)),Ok(Interface::Crb{control:0xfed4_0040}));
        assert_eq!(discover(&table(8,0xfed4_0040)),Ok(Interface::Unsupported{method:8}));
        assert_eq!(discover(&table(6,3)),Err(Error::Malformed));
        let mut bad=table(6,0);
        bad[40]^=1;
        assert_eq!(discover(&bad),Err(Error::Malformed));
        assert_eq!(discover(&bad[..51]),Err(Error::Malformed));
    }
    struct Mock {
        active:bool,ready:bool,go:bool,blocked:bool,
        burst:u16,now:u64,command:[u8;22],written:usize,
        response:[u8;27],read:usize,go_count:usize,released:usize,
    }
    impl Mock {
        fn new()->Self{Self{active:false,ready:false,go:false,blocked:false,
            burst:3,now:0,command:[0;22],written:0,response:RESPONSE,read:0,
            go_count:0,released:0}}
    }
    impl FifoIo for Mock {
        fn read8(&mut self,reg:u16)->u8{
            match reg {
                ACCESS=>ACCESS_VALID|if self.active{ACTIVE}else{0},
                FIFO=>{assert!(self.go);let b=self.response[self.read];self.read+=1;b},
                _=>panic!("unexpected byte read"),
            }
        }
        fn read32(&mut self,reg:u16)->u32{
            match reg {
                DID_VID=>0x1234_5678,
                STS=>{
                    // Like the QEMU model: no VALID before the first byte.
                    let s=(if self.go||self.written>0{VALID}else{0})|if self.go {
                        if !self.blocked && self.read<self.response.len(){DATA}else{0}
                    }else{(if self.ready{READY}else{0})|
                        (if self.written<self.command.len(){EXPECT}else{0})};
                    u32::from(s)|(u32::from(self.burst)<<8)
                }
                _=>panic!("unexpected word read"),
            }
        }
        fn write8(&mut self,reg:u16,value:u8){
            match (reg,value) {
                (ACCESS,REQUEST_USE)=>self.active=true,
                (ACCESS,ACTIVE)=>{self.active=false;self.released+=1;}
                (STS,READY)=>{self.ready=true;self.go=false;}
                (STS,GO)=>{assert_eq!(self.command,GET_FAMILY);self.go=true;self.go_count+=1;}
                (FIFO,b)=>{self.command[self.written]=b;self.written+=1;}
                _=>panic!("unexpected write"),
            }
        }
        fn now_us(&self)->u64{self.now}
        fn pause(&mut self){self.now+=1;}
    }
    #[test]
    fn fifo_probe_honors_bursts_and_releases_locality(){
        let mut io=Mock::new();
        let mut out=[0;64];
        let len=transmit(&mut io,&GET_FAMILY,&mut out,100,100).unwrap();
        assert_eq!(len,27);
        assert_eq!(verify_family(&out[..len]),Ok(()));
        assert_eq!(io.go_count,1);
        assert_eq!(io.released,1);
        assert!(!io.active);
    }
    #[test]
    fn fifo_timeout_and_malformed_response_never_resend_go(){
        let mut out=[0;64];
        let mut io=Mock::new();
        io.blocked=true;
        assert_eq!(transmit(&mut io,&GET_FAMILY,&mut out,10,100),Err(Error::Timeout));
        assert_eq!(io.go_count,1);
        assert_eq!(io.released,1);
        let mut io=Mock::new();
        io.burst=0;
        assert_eq!(transmit(&mut io,&GET_FAMILY,&mut out,100,5),Err(Error::Timeout));
        assert_eq!(io.go_count,0);
        assert_eq!(io.released,1);
        let mut io=Mock::new();
        io.response[5]=65;
        assert_eq!(transmit(&mut io,&GET_FAMILY,&mut out,100,100),Err(Error::ResponseTooLarge));
        assert_eq!(io.go_count,1);
        assert_eq!(io.released,1);
        let mut io=Mock::new();
        io.active=true;
        // Left active by the firmware.
        assert_eq!(transmit(&mut io,&GET_FAMILY,&mut out,100,100),Ok(27));
        assert_eq!(io.released,1);
    }
    #[test]
    fn family_parser_refuses_wrong_family_and_malformed_results(){
        assert_eq!(verify_family(&RESPONSE),Ok(()));
        let mut r=RESPONSE;
        r[23]=b'1';
        assert_eq!(verify_family(&r),Err(Error::Unsupported));
        let mut r=RESPONSE;
        r[18]=2;
        assert_eq!(verify_family(&r),Err(Error::Protocol));
        assert_eq!(verify_family(&[0x80,1,0,0,0,10,0,0,1,0]),Err(Error::Tpm(0x100)));
    }
}
