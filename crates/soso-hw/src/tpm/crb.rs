//! Direct-start TPM2 CRB, first x86 fixed-locality-page profile.
//! External RAM buffers and ACPI/SMC start methods require validated
//! resource ownership and additional transports; reject them here.
use super::{Error,FifoIo,GET_FAMILY,HEADER,LOCALITY_BYTES,FIFO_FIXED_BASE,message_len,Budget};

const LOC_STATE:u16=0;
const LOC_CTRL:u16=0x08;
const LOC_STS:u16=0x0c;
const INTF_ID:u16=0x30;
const REQ:u16=0x40;
const STS:u16=0x44;
const CANCEL:u16=0x48;
const START:u16=0x4c;
const CMD_SIZE:u16=0x58;
const CMD_ADDR:u16=0x5c;
const RSP_SIZE:u16=0x64;
const RSP_ADDR:u16=0x68;
const DATA_START:u64=0x80;
const LOC_VALID:u32=1<<7;
const LOC_ASSIGNED:u32=1<<1;
const LOC_NUMBER:u32=0x1c;
const GRANTED:u32=1;
const REQUEST:u32=1;
const RELINQUISH:u32=2;
const READY:u32=1;
const IDLE:u32=2;
const FATAL:u32=1;
const INVOKE:u32=1;

pub trait CrbIo:FifoIo {
    fn write32(&mut self,reg:u16,value:u32);
}
fn wait(io:&mut impl CrbIo,b:&mut Budget,reg:u16,mask:u32,value:u32)->Result<(),Error>{
    loop {
        b.step(io)?;
        let word=io.read32(reg);
        if word==u32::MAX{return Err(Error::Absent);}
        if word&mask==value{return Ok(());}
        io.pause();
    }
}
fn local(io:&mut impl CrbIo)->Result<(),Error>{
    let s=io.read32(LOC_STATE);
    if s==u32::MAX{return Err(Error::Absent);}
    let grant=io.read32(LOC_STS);
    if grant==u32::MAX{return Err(Error::Absent);}
    if s&(LOC_VALID|LOC_ASSIGNED|LOC_NUMBER)!=(LOC_VALID|LOC_ASSIGNED) ||
        grant&GRANTED==0 {return Err(Error::Protocol);}
    Ok(())
}
fn buffer(io:&mut impl CrbIo,size_reg:u16,addr_reg:u16)->Result<(u16,usize),Error>{
    let size=u64::from(io.read32(size_reg));
    let low=u64::from(io.read32(addr_reg));
    let high=u64::from(io.read32(addr_reg+4));
    let addr=low|(high<<32);
    let offset=addr.checked_sub(FIFO_FIXED_BASE).ok_or(Error::Unsupported)?;
    if offset<DATA_START || size<HEADER as u64 ||
        offset.checked_add(size).is_none_or(|end|end>LOCALITY_BYTES){
        return Err(Error::Unsupported);
    }
    Ok((offset as u16,size as usize))
}
fn run(io:&mut impl CrbIo,b:&mut Budget,command:&[u8],out:&mut [u8],
    issued:&mut bool)->Result<usize,Error>{
    local(io)?;
    if io.read32(START)&INVOKE!=0{return Err(Error::Protocol);}
    io.write32(REQ,READY);
    wait(io,b,REQ,READY,0)?;
    local(io)?;
    if io.read32(STS)&(FATAL|IDLE)!=0{return Err(Error::Protocol);}
    let (cmd,size)=buffer(io,CMD_SIZE,CMD_ADDR)?;
    let (rsp,rsp_size)=buffer(io,RSP_SIZE,RSP_ADDR)?;
    if command.len()>size || rsp_size<HEADER{return Err(Error::ResponseTooLarge);}
    // The full buffer must remain within the reserved locality MMIO page.
    for (i,&byte) in command.iter().enumerate(){io.write8(cmd+i as u16,byte);}
    local(io)?;
    *issued=true;
    io.write32(START,INVOKE);
    wait(io,b,START,INVOKE,0)?;
    local(io)?;
    if io.read32(STS)&FATAL!=0{return Err(Error::Protocol);}
    for (i,byte) in out[..HEADER].iter_mut().enumerate(){*byte=io.read8(rsp+i as u16);}
    let n=message_len(&out[..HEADER])?;
    if n>out.len() || n>rsp_size{return Err(Error::ResponseTooLarge);}
    for (i,byte) in out[HEADER..n].iter_mut().enumerate(){
        *byte=io.read8(rsp+(HEADER+i) as u16);
    }
    Ok(n)
}

/// Diagnostic probe never changes TPM state persistently.
pub fn probe(io:&mut impl CrbIo,out:&mut [u8],timeout_us:u64,max_polls:u32)
    ->Result<usize,Error>{
    transmit(io,&GET_FAMILY,out,timeout_us,max_polls)
}

/// Single command, exclusively owned locality 0. No automatic retry.
/// A caller must fence further mutating commands after an ambiguous error.
/// The transport does not authorize commands or expose raw user access.
pub fn transmit(io:&mut impl CrbIo,command:&[u8],out:&mut [u8],timeout_us:u64,max_polls:u32)
    ->Result<usize,Error>{
    if message_len(command)?!=command.len() || out.len()<HEADER{return Err(Error::Malformed);}
    let id=io.read32(INTF_ID);
    if id==u32::MAX{return Err(Error::Absent);}
    // InterfaceType[3:0] == 1 indicates CRB.
    if id&0xf!=1{return Err(Error::Unsupported);}
    let mut budget=Budget{deadline:io.now_us().saturating_add(timeout_us),polls:max_polls};
    wait(io,&mut budget,LOC_STATE,LOC_VALID,LOC_VALID)?;
    if io.read32(LOC_STATE)&LOC_ASSIGNED!=0{return Err(Error::Protocol);}
    io.write32(LOC_CTRL,REQUEST);
    let mut issued=false;
    let result=wait(io,&mut budget,LOC_STS,GRANTED,GRANTED)
        .and_then(|_|run(io,&mut budget,command,out,&mut issued));
    if local(io).is_ok(){
        let mut cleanup=Budget{deadline:io.now_us().saturating_add(100_000),polls:10_000};
        if io.read32(START)&INVOKE!=0{
            // A command already active before our START is not ours to
            // cancel. Leave this exceptional interface fenced.
            if !issued {return Err(Error::Protocol);}
            io.write32(CANCEL,INVOKE);
            wait(io,&mut cleanup,START,INVOKE,0)?;
            io.write32(CANCEL,0);
        }
        local(io)?;
        io.write32(REQ,IDLE);
        wait(io,&mut cleanup,REQ,IDLE,0)?;
        local(io)?;
        io.write32(LOC_CTRL,RELINQUISH);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    const RESPONSE:[u8;27]=[
        0x80,1,0,0,0,27,0,0,0,0,0,0,0,0,6,0,0,0,1,0,0,1,0,b'2',b'.',b'0',0,
    ];
    struct Mock {
        assigned:bool,idle:bool,started:bool,blocked:bool,
        address:u64,size:u32,now:u64,starts:u32,cancels:u32,released:u32,
        buffer:[u8;128],
    }
    impl Mock {
        fn new()->Self{Self{assigned:false,idle:true,started:false,blocked:false,
            address:FIFO_FIXED_BASE+DATA_START,size:128,now:0,starts:0,cancels:0,
            released:0,buffer:[0;128]}}
    }
    impl FifoIo for Mock {
        fn read8(&mut self,reg:u16)->u8{self.buffer[usize::from(reg)-DATA_START as usize]}
        fn read32(&mut self,reg:u16)->u32{
            match reg {
                INTF_ID=>1,
                LOC_STATE=>LOC_VALID|if self.assigned{LOC_ASSIGNED}else{0},
                LOC_STS=>u32::from(self.assigned),
                REQ=>0,
                STS=>if self.idle{IDLE}else{0},
                START=>u32::from(self.started),
                CMD_SIZE|RSP_SIZE=>self.size,
                CMD_ADDR|RSP_ADDR=>self.address as u32,
                0x60|0x6c=>(self.address>>32) as u32,
                _=>panic!("unexpected read"),
            }
        }
        fn write8(&mut self,reg:u16,value:u8){self.buffer[usize::from(reg)-DATA_START as usize]=value;}
        fn now_us(&self)->u64{self.now}
        fn pause(&mut self){self.now+=1;}
    }
    impl CrbIo for Mock {
        fn write32(&mut self,reg:u16,value:u32){
            match (reg,value) {
                (LOC_CTRL,REQUEST)=>self.assigned=true,
                (LOC_CTRL,RELINQUISH)=>{self.assigned=false;self.released+=1;}
                (REQ,READY)=>self.idle=false,
                (REQ,IDLE)=>self.idle=true,
                (START,INVOKE)=>{
                    assert_eq!(&self.buffer[..GET_FAMILY.len()],&GET_FAMILY);
                    self.starts+=1;
                    self.started=self.blocked;
                    if !self.blocked{self.buffer[..RESPONSE.len()].copy_from_slice(&RESPONSE);}
                }
                (CANCEL,INVOKE)=>{self.started=false;self.cancels+=1;}
                (CANCEL,0)=>{},
                _=>panic!("unexpected write"),
            }
        }
    }
    #[test]
    fn crb_probe_and_bounded_cancellation(){
        let mut io=Mock::new();
        let mut out=[0;64];
        let n=probe(&mut io,&mut out,100,100).unwrap();
        assert_eq!(super::super::verify_family(&out[..n]),Ok(()));
        assert_eq!(io.starts,1);
        assert_eq!(io.released,1);
        let mut io=Mock::new();
        assert_eq!(transmit(&mut io,&GET_FAMILY[..10],&mut out,100,100),Err(Error::Malformed));
        assert_eq!(io.starts,0);
        let mut io=Mock::new();
        io.blocked=true;
        assert_eq!(probe(&mut io,&mut out,10,100),Err(Error::Timeout));
        assert_eq!(io.starts,1);
        assert_eq!(io.cancels,1);
        assert_eq!(io.released,1);
    }
    #[test]
    fn crb_never_uses_unvalidated_buffers_or_steals_locality(){
        let mut out=[0;64];
        for (addr,size) in [(0x1000,128),(FIFO_FIXED_BASE+0x40,128),
                            (FIFO_FIXED_BASE+0xff0,128),(FIFO_FIXED_BASE+0x80,9)] {
            let mut io=Mock::new();
            io.address=addr;
            io.size=size;
            assert_eq!(probe(&mut io,&mut out,100,100),Err(Error::Unsupported));
            assert_eq!(io.starts,0);
            assert_eq!(io.released,1);
        }
        let mut io=Mock::new();
        io.assigned=true;
        assert_eq!(probe(&mut io,&mut out,100,100),Err(Error::Protocol));
        assert_eq!(io.starts,0);
        assert_eq!(io.released,0);
    }
}
