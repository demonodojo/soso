//! Optional TPM 2.0 diagnostic probe. Not part of default boot and not
//! a quota authority yet. The probe sends only TPM2_GetCapability.
//! It never provisions, clears, writes NV, extends PCRs or runs Startup.
use soso_hw::tpm::{self,FifoIo,Interface};

#[cfg(feature = "tpm-nv")]
mod nv;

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
                Err(e)=>crate::klogln!("tpm: FIFO probe failed: {:?}",e),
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
                Err(e)=>crate::klogln!("tpm: CRB probe failed: {:?}",e),
            }
        }
        Ok(Interface::Unsupported{method})=>crate::klogln!("tpm: unsupported ACPI start method {}",method),
        Err(e)=>crate::klogln!("tpm: invalid ACPI TPM2 table: {:?}",e),
    }
}
