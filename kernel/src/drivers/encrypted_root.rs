//! Open the encrypted root with the boot secrets sealed in the TPM and keep it
//! mounted, read only, as the only root. Experimental, out of every release.
//!
//! The secrets are available from power-on until the kernel register is
//! closed. That must happen before any user code runs, whatever root is
//! mounted in the end, so closing it does not depend on finding a keyring.
//!
//! The mount borrows both disks, the TPM and the eleven credentials in nested
//! frames that cannot be stored anywhere. They stay on the stack of a
//! coroutine, which runs only while a file is being looked up or read.
use alloc::boxed::Box;
use block_dev::BlockDevice;
use soso_secrets::{Error,block::{DataKey,journal::RootAuthority},
    boot_keyring::tpm::measure,boot_root::Area,
    encrypted_storage::{Storage,read_view::root::{Root,RootView},pooled::primary_mount::Consumer}};
use soso_update_core::boot_measure::PCR;
use crate::{println,task::pila::{Corrutina,Cruce}};
use super::{nvme,tpm::StorageTransport};

const SLOTS:usize=2;
const CLOSED:[u8;32]=[0xff;32];
/// Opening takes 220 KiB with unoptimized dependencies, measured in QEMU.
const STACK:usize=2*1024*1024;

/// Where it stopped, for the console. No fallback to another root.
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
enum Step{Tpm,Area,Keyring,Close,Mount}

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

/// After `Step::Tpm` or `Step::Close` the secrets may still be within reach:
/// do not run user code then.
fn open<C:Consumer>(consumer:&mut C)->Result<C::Output,(Step,Error)>{
    let area=find_area();
    let mut tpm=StorageTransport::acquire().map_err(|e|(Step::Tpm,e))?;
    let opened=match &area{
        Ok(area)=>area.unlock_with_tpm(&mut tpm).map_err(|e|(Step::Keyring,e)),
        Err(e)=>Err((Step::Area,*e)),
    };
    measure(&mut tpm,PCR,CLOSED).map_err(|e|(Step::Close,e))?;
    // The keyring is still on the disk, and must no longer open.
    if let Ok(area)=&area{
        if area.unlock_with_tpm(&mut tpm).is_ok(){return Err((Step::Close,Error::Authentication));}
    }
    drop(tpm);
    let (descriptor,_,secrets)=opened?;
    nvme::with_boot_root(&descriptor,secrets,consumer).map_err(|e|(Step::Mount,e))
}

type Job=dyn FnMut(&mut dyn Root);
/// Shared by both sides. Only one of them runs at a time.
struct Exchange{job:Option<*mut Job>,mounted:bool,stopped:Option<(Step,Error)>}
struct Session{coroutine:Corrutina,exchange:*mut Exchange}
// The pointers lead to heap that only this session uses, under its lock.
unsafe impl Send for Session{}
static SESSION:spin::Once<spin::Mutex<Session>>=spin::Once::new();

/// Keeps the mount open and runs what each call leaves for it.
struct Serve{link:*mut Cruce,exchange:*mut Exchange}
impl Consumer for Serve{
    type Output=core::convert::Infallible;
    fn consume<D:BlockDevice,A:RootAuthority>(&mut self,storage:&mut Storage<'_,D>,root:&mut A,
        key:&DataKey,slots:u64)->Result<Self::Output,Error>{
        let mut view=RootView::open(storage,root,key,slots).map_err(|_|Error::Authentication)?;
        unsafe{(*self.exchange).mounted=true;}
        loop{
            unsafe{Cruce::ceder(self.link);}
            if let Some(job)=unsafe{(&mut *self.exchange).job.take()}{unsafe{(&mut *job)(&mut view);}}
        }
    }
}
extern "C" fn serve(link:*mut Cruce,exchange:*mut Exchange)->!{
    let stopped=match open(&mut Serve{link,exchange}){Ok(never)=>match never{},Err(e)=>e};
    unsafe{
        (*exchange).stopped=Some(stopped);
        loop{Cruce::ceder(link);}
    }
}

/// Run `f` on the mounted root. Like any lock of the filesystem, never from
/// an interrupt. `None`: there is no mounted root.
pub(crate) fn with<R>(f:impl FnOnce(&mut dyn Root)->R)->Option<R>{
    let mut session=SESSION.get()?.lock();
    let (mut f,mut out)=(Some(f),None);
    let mut job=|root:&mut dyn Root|if let Some(f)=f.take(){out=Some(f(root));};
    let job:&mut (dyn FnMut(&mut dyn Root)+'_)=&mut job;
    // The coroutine takes it and gives it up before this frame goes on.
    let job=unsafe{core::mem::transmute::<*mut (dyn FnMut(&mut dyn Root)+'_),*mut Job>(job)};
    unsafe{(*session.exchange).job=Some(job);}
    session.coroutine.entrar();
    drop(session);
    out
}

fn mount()->Result<(),(Step,Error)>{
    let exchange=Box::into_raw(Box::new(Exchange{job:None,mounted:false,stopped:None}));
    let mut coroutine=Corrutina::nueva(STACK,serve,exchange);
    coroutine.entrar();
    let (mounted,stopped)=unsafe{((*exchange).mounted,(*exchange).stopped)};
    // A coroutine that stopped is kept as well: it may hold secrets, and
    // freeing its stack would hand them to the next allocation.
    SESSION.call_once(||spin::Mutex::new(Session{coroutine,exchange}));
    match stopped{
        Some(e)=>Err(e),
        None if mounted=>Ok(()),
        None=>Err((Step::Mount,Error::InvalidContext)),
    }
}

/// A kernel built for the encrypted root has no other one: without it the
/// machine stops here, before any user code and without an emergency console.
pub(crate) fn boot(){
    #[cfg(feature="v12-test-encrypted-root")]
    show_inputs();
    match mount(){
        Ok(())=>{
            crate::task::v12_io::admit_encrypted_root();
            println!("V12_ENCRYPTED_ROOT_MOUNTED");
        }
        Err((step,e))=>{
            println!("V12_ENCRYPTED_ROOT_FAILED {:?} {:?}",step,e);
            stop();
        }
    }
}

/// Launch `/bin/init` from the encrypted root. There is no kernel shell to
/// fall back to: it would sit next to an open root.
pub(crate) fn launch_init()->!{
    match crate::task::spawn("/bin/init","",0){
        Ok(pid)=>{
            println!("V12_ENCRYPTED_INIT_STARTED {pid}");
            crate::task::schedule()
        }
        Err(e)=>{println!("V12_ENCRYPTED_INIT_FAILED {e}");stop()}
    }
}

fn stop()->!{
    #[cfg(feature="v12-test-encrypted-root")]
    crate::qemu::exit(crate::qemu::ExitCode::Failed);
    #[cfg(not(feature="v12-test-encrypted-root"))]
    {
        x86_64::instructions::interrupts::disable();
        loop{x86_64::instructions::hlt();}
    }
}

/// The disposable guest ends with its init.
#[cfg(feature="v12-test-encrypted-root")]
pub(crate) fn init_finished(code:u8)->!{
    use crate::qemu::{self,ExitCode};
    if let Some(session)=SESSION.get(){
        println!("V12_ENCRYPTED_ROOT_STACK {}",session.lock().coroutine.usada());
    }
    println!("V12_ENCRYPTED_INIT_EXIT {code}");
    qemu::exit(if code==0{ExitCode::Success}else{ExitCode::Failed})
}

/// What the host needs to provision the disks.
#[cfg(feature="v12-test-encrypted-root")]
fn show_inputs(){
    use soso_secrets::boot_keyring::tpm::Pcrs;
    use crate::print;
    fn show(name:&str,bytes:&[u8]){
        print!("{} ",name);for b in bytes{print!("{:02x}",b);}println!();
    }
    for slot in 0..SLOTS{
        if let Some(id)=nvme::offline_fingerprint(slot){
            show(if slot==0{"V12_NVME0"}else{"V12_NVME1"},&id);
        }
    }
    let registers=StorageTransport::acquire().and_then(|mut tpm|Pcrs::read(&mut tpm,(1<<4)|(1<<PCR)));
    match registers{
        Ok(now)=>{
            show("V12_PCR4",now.value(4).unwrap_or(&[0;32]));
            show("V12_PCR11",now.value(PCR).unwrap_or(&[0;32]));
        }
        Err(e)=>println!("V12_PCR_FAILED {:?}",e),
    }
}
