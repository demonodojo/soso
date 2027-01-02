//! Optional TPM 2.0 diagnostic probe. Not part of default boot and not
//! a quota authority yet. The probe sends only TPM2_GetCapability.
//! It never provisions, clears, writes NV, extends PCRs or runs Startup.
use soso_hw::tpm::{self,FifoIo,Interface};

#[cfg(feature = "tpm-nv")]
mod nv;

// One nonblocking owner of the TPM locality, including diagnostics.
// A transport error is ambiguous; quarantine the locality until reboot.
static TPM_LEASE:spin::Mutex<bool>=spin::Mutex::new(false);

struct MmioFifo { base:u64 }
impl FifoIo for MmioFifo {
    fn read8(&mut self,reg:u16)->u8 {
        unsafe {core::ptr::read_volatile((self.base+u64::from(reg)) as *const u8)}
    }
    fn read32(&mut self,reg:u16)->u32 {
        unsafe {core::ptr::read_volatile((self.base+u64::from(reg)) as *const u32)}
    }
    fn write8(&mut self,reg:u16,value:u8) {
        unsafe {core::ptr::write_volatile((self.base+u64::from(reg)) as *mut u8,value)}
    }
    fn now_us(&self)->u64 {crate::arch::tsc::now_ns()/1000}
    fn pause(&mut self) {crate::arch::tsc::spin_us(50);}
}

impl tpm::crb::CrbIo for MmioFifo {
    fn write32(&mut self,reg:u16,value:u32) {
        unsafe {core::ptr::write_volatile((self.base+u64::from(reg)) as *mut u32,value)}
    }
}

/// Boot BSP only, after ACPI discovery and TSC calibration. No driver
/// instance or raw TPM access is published to userspace.
pub(crate) fn probe() {
    let Some(mut lease)=TPM_LEASE.try_lock() else{return;};
    if *lease{return;}
    let Some(table)=crate::arch::acpi::tabla_bytes(b"TPM2") else {
        crate::klogln!("tpm: no ACPI TPM2 table");
        return;
    };
    match tpm::discover(table) {
        Ok(Interface::Fifo{base})=>{
            // The first experimental x86 profile accepts only the fixed
            // PTP MMIO window. Do not map arbitrary firmware addresses
            // before resource ownership/overlap validation is implemented.
            if base!=tpm::FIFO_FIXED_BASE || !crate::arch::tsc::ready() {
                crate::klogln!("tpm: FIFO probe unsupported resource or clock");
                return;
            }
            crate::mm::ensure_mmio_mapped(base,tpm::LOCALITY_BYTES);
            let mut io=MmioFifo{base:crate::mm::phys_to_virt(base).as_u64()};
            let mut response=[0;64];
            let result=tpm::transmit(&mut io,&tpm::GET_FAMILY,&mut response,2_000_000,50_000)
                .and_then(|n|tpm::verify_family(&response[..n]));
            match result {
                Ok(())=>crate::klogln!("tpm: TPM 2.0 FIFO GetCapability OK"),
                Err(e)=>{*lease=true;crate::klogln!("tpm: FIFO probe failed: {:?}",e);},
            }
        }
        Ok(Interface::Crb{control})=>{
            // Only the fixed locality-zero PC Client MMIO profile.
            // Never follow arbitrary firmware-provided buffer addresses.
            let base=tpm::FIFO_FIXED_BASE;
            if control!=base+0x40 || !crate::arch::tsc::ready() {
                crate::klogln!("tpm: CRB probe unsupported resource or clock");
                return;
            }
            crate::mm::ensure_mmio_mapped(base,tpm::LOCALITY_BYTES);
            let mut io=MmioFifo{base:crate::mm::phys_to_virt(base).as_u64()};
            let mut response=[0;64];
            let result=tpm::crb::probe(&mut io,&mut response,2_000_000,50_000)
                .and_then(|n|tpm::verify_family(&response[..n]));
            match result {
                Ok(())=>crate::klogln!("tpm: TPM 2.0 CRB GetCapability OK"),
                Err(e)=>{*lease=true;crate::klogln!("tpm: CRB probe failed: {:?}",e);},
            }
        }
        Ok(Interface::Unsupported{method})=>crate::klogln!("tpm: unsupported ACPI start method {}",method),
        Err(e)=>crate::klogln!("tpm: invalid ACPI TPM2 table: {:?}",e),
    }
}


/// Experimental bridge to the common custody-backed authenticated NV
/// client. No provisioning, no raw command entrypoint from userspace,
/// no installed boot caller. Setup must independently authenticate
/// the physical TPM identity and its pinned NV definitions before
/// handing this transport to the common client.
#[cfg(feature="tpm-storage-pool")]
pub(crate) struct StorageTransport{
    io:MmioFifo,
    crb:bool,
    lease:spin::MutexGuard<'static,bool>,
}
#[cfg(feature="tpm-storage-pool")]
impl StorageTransport{
    pub(crate) fn acquire()->Result<Self,soso_secrets::Error>{
        use soso_secrets::Error;
        let lease=TPM_LEASE.try_lock().ok_or(Error::Authentication)?;
        if *lease || !crate::arch::tsc::ready(){return Err(Error::Authentication);}
        let table=crate::arch::acpi::tabla_bytes(b"TPM2").ok_or(Error::InvalidContext)?;
        let crb=match tpm::discover(table).map_err(|_|Error::InvalidContext)?{
            Interface::Fifo{base} if base==tpm::FIFO_FIXED_BASE=>false,
            Interface::Crb{control} if control==tpm::FIFO_FIXED_BASE+0x40=>true,
            _=>return Err(Error::InvalidContext),
        };
        let base=tpm::FIFO_FIXED_BASE;
        crate::mm::ensure_mmio_mapped(base,tpm::LOCALITY_BYTES);
        Ok(Self{io:MmioFifo{base:crate::mm::phys_to_virt(base).as_u64()},crb,lease})
    }
}
#[cfg(feature="tpm-storage-pool")]
impl soso_secrets::tpm_authority::Transport for StorageTransport{
    fn exchange(&mut self,command:&[u8],response:&mut [u8])->Result<usize,soso_secrets::Error>{
        use soso_secrets::Error;
        if *self.lease{return Err(Error::Authentication);}
        #[cfg(feature="v12-test-encrypted-root")]
        let _time=super::encrypted_root::cost::TPM.start();
        // TPM2_NV_Extend: the only command that wears the TPM's memory.
        #[cfg(feature="v12-test-encrypted-root")]
        if command.get(6..10)==Some(&0x136u32.to_be_bytes()[..]){
            super::encrypted_root::cost::EXTENDS.fetch_add(1,core::sync::atomic::Ordering::Relaxed);
        }
        let result=if self.crb{
            tpm::crb::transmit(&mut self.io,command,response,2_000_000,50_000)
        }else{
            tpm::transmit(&mut self.io,command,response,2_000_000,50_000)
        };
        if result.is_err(){*self.lease=true;}
        result.map_err(|_|Error::Authentication)
    }
    fn fence(&mut self){*self.lease=true;}
}

/// Ends the guest. The host compares the printed register with the kernel it
/// put in the image; here the keyring must open with it and close after it.
#[cfg(feature="v12-test-measured-boot")]
pub(crate) fn measured_boot_fixture()->!{
    use crate::qemu::{self,ExitCode};
    match measured_boot_keyring(){
        Ok(())=>{crate::println!("V12_MEASURED_KEYRING_OK");qemu::exit(ExitCode::Success)}
        Err(e)=>{crate::println!("V12_MEASURED_KEYRING_FAILED {:?}",e);qemu::exit(ExitCode::Failed)}
    }
}
#[cfg(feature="v12-test-measured-boot")]
fn measured_boot_keyring()->Result<(),soso_secrets::Error>{
    use soso_secrets::{Error,boot_keyring::{BootSecrets,Keyring,tpm::{Pcrs,measure}},
        encrypted_storage::pooled::primary_mount::provision::media::BootstrapSecrets};
    use soso_update_core::boot_measure::PCR;
    const DEVICE:[u8;16]=[31;16];
    const BINDING:[u8;32]=[32;32];
    const LOADER:u32=4;
    let secret=|i:usize|BootstrapSecrets{auth:[2*i as u8+1;32].into(),protector:[2*i as u8+2;32].into()};
    let secrets=BootSecrets{base:core::array::from_fn(secret),inventory:secret(9),selector:secret(10)};
    let mut tpm=StorageTransport::acquire()?;
    let now=Pcrs::read(&mut tpm,(1<<LOADER)|(1<<PCR))?;
    for pcr in [LOADER,PCR]{
        crate::print!("V12_PCR{} ",pcr);
        for b in now.value(pcr).ok_or(Error::InvalidContext)?{crate::print!("{:02x}",b);}
        crate::println!();
    }
    let (mut ring,unlocked,_)=Keyring::create(DEVICE,BINDING,1,&secrets)?;
    unlocked.enroll_tpm(&mut ring,0,&mut tpm,&now)?;
    let ring=Keyring::decode(ring.encode(),DEVICE,BINDING)?;
    let (_,opened)=ring.unlock_with_tpm(&mut tpm)?;
    if opened.selector.protector!=secrets.selector.protector{return Err(Error::Authentication);}
    // Nothing started later can take them out again in this boot.
    measure(&mut tpm,PCR,[0xff;32])?;
    if ring.unlock_with_tpm(&mut tpm).is_ok(){return Err(Error::Authentication);}
    Ok(())
}
