//! Open the encrypted root with the boot secrets sealed in the TPM.
//! Experimental: read only, without a VFS behind it and out of every release.
//!
//! The secrets are available from power-on until the kernel register is
//! closed. That must happen before any user code runs, whatever root is
//! mounted in the end, so closing it does not depend on finding a keyring.
use soso_secrets::{Error,boot_keyring::tpm::measure,boot_root::Area,
    encrypted_storage::pooled::primary_mount::Consumer};
use soso_update_core::boot_measure::PCR;
use super::{nvme,tpm::StorageTransport};

const SLOTS:usize=2;
const CLOSED:[u8;32]=[0xff;32];

/// Where it stopped, for the console. No fallback to another root.
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub(crate) enum Step{Tpm,Area,Keyring,Close,Mount}

/// Exactly one medium may carry a boot area.
fn find_area()->Result<Area,Error>{
    let mut found=None;
    for slot in 0..SLOTS{
        if let Some(area)=nvme::read_boot_area(slot)?{
            if found.replace(area).is_some(){return Err(Error::Authentication);}
        }
    }
    found.ok_or(Error::InvalidContext)
}

/// Needs the big stack of `task::pila`. After `Step::Tpm` or `Step::Close`
/// the secrets may still be within reach: do not run user code then.
pub(crate) fn open<C:Consumer>(consumer:&mut C)->Result<C::Output,(Step,Error)>{
    let area=find_area();
    let mut tpm=StorageTransport::acquire().map_err(|e|(Step::Tpm,e))?;
    let opened=area.map_err(|e|(Step::Area,e))
        .and_then(|a|a.unlock_with_tpm(&mut tpm).map_err(|e|(Step::Keyring,e)));
    measure(&mut tpm,PCR,CLOSED).map_err(|e|(Step::Close,e))?;
    drop(tpm);
    let (descriptor,_,secrets)=opened?;
    nvme::with_boot_root(&descriptor,secrets,consumer).map_err(|e|(Step::Mount,e))
}

#[cfg(feature="v12-test-encrypted-root")]
pub(crate) fn test()->!{
    use crate::{println,qemu::{self,ExitCode}};
    let (result,used)=crate::task::pila::con_pila_medida(8*1024*1024,fixture);
    println!("V12_ENCRYPTED_ROOT_STACK {}",used);
    match result{
        Ok(())=>{println!("V12_ENCRYPTED_ROOT_OK");qemu::exit(ExitCode::Success)}
        Err((step,e))=>{println!("V12_ENCRYPTED_ROOT_FAILED {:?} {:?}",step,e);qemu::exit(ExitCode::Failed)}
    }
}
/// Prints what the host needs to provision the disks, then opens the root and
/// reads the file the provisioning left in it.
#[cfg(feature="v12-test-encrypted-root")]
fn fixture()->Result<(),(Step,Error)>{
    use block_dev::BlockDevice;
    use soso_secrets::{block::{DataKey,journal::RootAuthority},boot_keyring::tpm::Pcrs,
        encrypted_storage::{Storage,read_view::ReadView}};
    use sosofs::permissions::Identity;
    use crate::{print,println};
    fn show(name:&str,bytes:&[u8]){
        print!("{} ",name);for b in bytes{print!("{:02x}",b);}println!();
    }
    for slot in 0..SLOTS{
        if let Some(id)=nvme::offline_fingerprint(slot){
            show(if slot==0{"V12_NVME0"}else{"V12_NVME1"},&id);
        }
    }
    {
        let mut tpm=StorageTransport::acquire().map_err(|e|(Step::Tpm,e))?;
        let now=Pcrs::read(&mut tpm,(1<<4)|(1<<PCR)).map_err(|e|(Step::Tpm,e))?;
        show("V12_PCR4",now.value(4).unwrap_or(&[0;32]));
        show("V12_PCR11",now.value(PCR).unwrap_or(&[0;32]));
    }
    struct ReadFile;
    impl Consumer for ReadFile{
        type Output=();
        fn consume<D:BlockDevice,A:RootAuthority>(&mut self,storage:&mut Storage<'_,D>,root:&mut A,
            key:&DataKey,slots:u64)->Result<(),Error>{
            let mut view=ReadView::open(storage,root,key,Identity{uid:0,gid:0,groups:&[]},1,slots)
                .map_err(|_|Error::Authentication)?;
            let mut out=[0;14];
            let n=view.read("/persistent",0,&mut out).map_err(|_|Error::Authentication)?;
            if n!=14 || &out!=b"before restart"{return Err(Error::Authentication);}
            println!("V12_ENCRYPTED_ROOT_READ /persistent");
            Ok(())
        }
    }
    open(&mut ReadFile)?;
    // The keyring is still on the disk, and no longer opens.
    let mut tpm=StorageTransport::acquire().map_err(|e|(Step::Close,e))?;
    let area=find_area().map_err(|e|(Step::Close,e))?;
    if area.unlock_with_tpm(&mut tpm).is_ok(){return Err((Step::Close,Error::Authentication));}
    println!("V12_ENCRYPTED_ROOT_CLOSED");
    Ok(())
}
