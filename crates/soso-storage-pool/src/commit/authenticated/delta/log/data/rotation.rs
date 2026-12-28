//! Two independently provisioned disjoint metadata banks. Bank identity
//! is selected by a second monotonic authority, not by scanning for the
//! newest log. The map authority still commits each data transaction.
//! Both bank handles and the data device must be held under one exclusive
//! physical lease, with a binding covering all three actual ranges.
use super::*;
use block_dev::BlockError;
const MAGIC:&[u8;8]=b"SOSPBN01";
pub const BANK_PIN_BYTES:usize=144;

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct BankPin{
    pub binding:[u8;32],
    pub revision:u64,
    pub bank:u8,
    pub base:MapPin,
}
impl BankPin{
    pub fn encode(self)->Result<[u8;BANK_PIN_BYTES],CommitError>{
        if self.binding==[0;32] || self.revision==0 || self.bank>1 ||
            self.bank!=((self.revision-1)&1) as u8{return Err(CommitError::Corrupt);}
        let mut bytes=[0;BANK_PIN_BYTES];
        bytes[..8].copy_from_slice(MAGIC);bytes[8..40].copy_from_slice(&self.binding);
        bytes[40..48].copy_from_slice(&self.revision.to_le_bytes());bytes[48]=self.bank;
        bytes[56..].copy_from_slice(&self.base.encode()?);Ok(bytes)
    }
    pub fn decode(bytes:&[u8])->Result<Self,CommitError>{
        if bytes.len()!=BANK_PIN_BYTES || &bytes[..8]!=MAGIC{return Err(CommitError::Corrupt);}
        let pin=Self{binding:bytes[8..40].try_into().unwrap(),revision:read_u64(&bytes[40..48]),
            bank:bytes[48],base:MapPin::decode(&bytes[56..])?};
        if pin.encode()?.as_slice()!=bytes{return Err(CommitError::Corrupt);}Ok(pin)
    }
}
pub trait BankAuthority{
    fn current(&mut self)->Result<BankPin,CommitError>;
    fn compare_exchange(&mut self,old:BankPin,next:BankPin)->Result<(),CommitError>;
}
pub struct Banks<B:BlockDevice,S:BankAuthority>{
    devices:[B;2],selector:S,selected:BankPin,
}
impl<B:BlockDevice,S:BankAuthority> Banks<B,S>{
    fn open(devices:[B;2],mut selector:S,binding:[u8;32])->Result<Self,CommitError>{
        let selected=selector.current()?;selected.encode()?;
        if selected.binding!=binding || devices.iter().any(|d|d.block_count()<2){
            return Err(CommitError::Geometry);
        }
        Ok(Self{devices,selector,selected})
    }
}
impl<B:BlockDevice,S:BankAuthority> BlockDevice for Banks<B,S>{
    fn block_count(&self)->u64{self.devices[self.selected.bank as usize].block_count()}
    fn read_block(&mut self,n:u64,out:&mut Block)->Result<(),BlockError>{
        self.devices[self.selected.bank as usize].read_block(n,out)
    }
    fn write_block(&mut self,n:u64,bytes:&Block)->Result<(),BlockError>{
        self.devices[self.selected.bank as usize].write_block(n,bytes)
    }
    fn flush(&mut self)->Result<(),BlockError>{self.devices[self.selected.bank as usize].flush()}
    fn invalidate_block(&mut self,n:u64){self.devices[self.selected.bank as usize].invalidate_block(n)}
    fn invalidate_all(&mut self){self.devices[self.selected.bank as usize].invalidate_all()}
    fn last_read_cached(&self)->bool{self.devices[self.selected.bank as usize].last_read_cached()}
}

pub struct Rotating<B:BlockDevice,D:BlockDevice,A:MapAuthority,S:BankAuthority>{
    session:DataLog<Banks<B,S>,D,A>,
}
impl<B:BlockDevice,D:BlockDevice,A:MapAuthority,S:BankAuthority> Rotating<B,D,A,S>{
    pub fn open(devices:[B;2],data:D,mut authority:A,selector:S,bank_binding:[u8;32],
        pool_binding:[u8;32],start:u64,blocks:u64,map_capacity:usize)->Result<Self,CommitError>{
        let mut banks=Banks::open(devices,selector,bank_binding)?;
        let selected=banks.selected;
        let pin=authority.current()?;
        if selected.base.binding!=pool_binding || selected.base.generation>pin.generation{
            return Err(CommitError::Conflict);
        }
        let count=banks.block_count();
        let (kind,base,_,_)=read_record(&mut banks,&authority,0,count)?;
        if kind!=BASE || base!=selected.base{return Err(CommitError::Corrupt);}
        let mut session=DataLog::open(banks,data,authority,pool_binding,start,blocks,map_capacity)?;
        if session.log.dev.selector.current()?!=selected{return Err(CommitError::Conflict);}
        Ok(Self{session})
    }
    pub fn pin(&self)->Result<MapPin,CommitError>{self.session.pin()}
    pub fn snapshot(&self)->Result<crate::Snapshot,CommitError>{self.session.snapshot()}
    pub fn bank(&self)->Result<BankPin,CommitError>{self.pin()?;Ok(self.session.log.dev.selected)}
    pub fn read(&mut self,id:VolumeId,logical:u64,out:&mut DataBlock)->Result<(),CommitError>{
        self.session.read(id,logical,out)
    }
    /// Rotate only to the independently known inactive region. Verify
    /// the new base, commit the selector, then switch the in-memory
    /// bank. The previous bank remains untouched until a later rotation.
    /// No map revision change and no data I/O. Any uncertain result
    /// requires recovery of both authorities and reset/drain of devices.
    pub fn rotate(&mut self)->Result<BankPin,CommitError>{
        self.session.check()?;
        let log=&mut self.session.log;
        let old=log.dev.selected;let pin=log.pin;
        let next=BankPin{binding:old.binding,revision:old.revision.checked_add(1)
            .ok_or(CommitError::GenerationOverflow)?,bank:1-old.bank,base:pin};
        next.encode()?;
        let bytes=image::encode_with_capacity(&log.active,pin.generation,log.map_capacity)?;
        let target=&mut log.dev.devices[next.bank as usize];
        let count=target.block_count();end_of(0,bytes.len(),count)?;
        log.fenced=true;
        if log.authority.current()?!=pin || log.dev.selector.current()?!=old{
            return Err(CommitError::Conflict);
        }
        // Retire only the inactive bank's header, then stage the base.
        // Old tail is irrelevant: recovery stops at the selected pin.
        let end=write_record(target,&log.authority,0,count,BASE,pin,&bytes)?;
        log.dev.selector.compare_exchange(old,next)?;
        if log.dev.selector.current()?!=next || log.authority.current()?!=pin{
            return Err(CommitError::Conflict);
        }
        log.dev.selected=next;log.end=end;log.blocks=count;log.fenced=false;
        Ok(next)
    }
    /// When the next delta does not fit, compact automatically if both
    /// the base and delta fit in the alternate physical bank. No retry
    /// following I/O or NV errors. Exhaustion is a geometry constraint.
    pub fn publish(&mut self,expected:MapPin,candidate:Allocator,writes:&[NewBlock<'_>])
        ->Result<MapPin,CommitError>{
        if self.pin()?!=expected{return Err(CommitError::StaleGeneration);}
        let log=&self.session.log;
        let (_,delta)=super::super::super::encode(&log.authority,expected,&log.active,&candidate,
            log.map_capacity,usize::MAX)?;
        if end_of(log.end,delta.len(),log.blocks).is_err(){
            let base=image::encode_with_capacity(&log.active,expected.generation,log.map_capacity)?;
            let target=log.dev.devices[1-log.dev.selected.bank as usize].block_count();
            let end=end_of(0,base.len(),target)?;
            end_of(end,delta.len(),target)?;
            self.rotate()?;
        }
        self.session.publish(expected,candidate,writes)
    }
    #[cfg(test)]
    pub(crate) fn into_parts(self)->([B;2],D,A,S){
        let (banks,data,authority)=self.session.into_parts();
        (banks.devices,data,authority,banks.selector)
    }
}
