//! Open the encrypted root with the boot secrets sealed in the TPM and keep it
//! mounted as the only root. Experimental, out of every release.
//!
//! The secrets are available from power-on until the kernel register is
//! closed. That must happen before any user code runs, whatever root is
//! mounted in the end, so closing it does not depend on finding a keyring.
//!
//! The mount borrows both disks, the TPM and the eleven credentials in nested
//! frames that cannot be stored anywhere. They stay on the stack of a
//! coroutine, which runs only while a call is being served.
use alloc::boxed::Box;
use block_dev::BlockDevice;
use soso_secrets::{Error,block::{DataKey,journal::RootAuthority},
    boot_keyring::{BootSecrets,TypedKey,tpm::measure},boot_root::{Area,Descriptor},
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

/// The TPM does not recognize this boot: another kernel or another
/// firmware. Only the owner can tell whether that was expected. Asked
/// once the kernel register is closed and before any user code; what is typed
/// is never shown nor logged. The TPM is not sealed again to this boot, so
/// the next one asks as well.
fn ask_recovery(area:&Area)->Result<(Descriptor,BootSecrets),(Step,Error)>{
    #[cfg(feature="drv-usb")]
    super::usb_storage::init();
    super::kbd::init();
    println!("This machine cannot open its disk by itself: its software or its firmware");
    println!("changed. If you did not expect it, turn it off and do not type the key.");
    for left in (0..RECOVERY_TRIES).rev(){
        println!("V12_ENCRYPTED_ROOT_RECOVERY recovery key ({} groups of 5), then Enter:",TypedKey::GROUPS);
        let typed=read_hidden();
        super::kbd::forget();
        let Some(typed)=typed.map_err(|e|(Step::Keyring,e))? else{break;};
        match typed.finish().and_then(|key|area.unlock_with_recovery(&key)){
            Ok((descriptor,_,secrets))=>{
                println!("V12_ENCRYPTED_ROOT_RECOVERED");
                return Ok((descriptor,secrets));
            }
            Err(Error::InvalidKey)=>println!("That is not a complete key: check what you typed. Tries left: {left}"),
            Err(_)=>println!("That key does not open this disk. Tries left: {left}"),
        }
    }
    Err((Step::Keyring,Error::Authentication))
}
const RECOVERY_TRIES:usize=5;
/// Nobody in front of the machine: stop, as without a recovery key.
const TYPING_NS:u64=600_000_000_000;
/// One line from the keyboard or the serial console, with an asterisk per
/// symbol. `None`: it took too long.
fn read_hidden()->Result<Option<TypedKey>,Error>{
    use crate::{arch::tsc::now_ns,print};
    let mut typed=TypedKey::new()?;
    let since=now_ns();
    while now_ns().saturating_sub(since)<TYPING_NS{
        let Some(byte)=super::serial::read_byte() else{
            core::hint::spin_loop();
            continue;
        };
        match byte{
            b'\r'|b'\n'=>{println!();return Ok(Some(typed));}
            8|0x7f=>if typed.erase(){print!("\x08 \x08");},
            _=>if typed.push(byte){print!("*");},
        }
    }
    println!();
    Ok(None)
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
    let (descriptor,secrets)=match (opened,&area){
        (Ok((descriptor,_,secrets)),_)=>(descriptor,secrets),
        (Err((Step::Keyring,_)),Ok(area))=>ask_recovery(area)?,
        (Err(e),_)=>return Err(e),
    };
    nvme::with_boot_root(&descriptor,secrets,consumer).map_err(|e|(Step::Mount,e))
}

type Job=dyn FnMut(&mut dyn Root);
/// Shared by both sides. Only one of them runs at a time.
struct Exchange{job:Option<*mut Job>,mounted:bool,stopped:Option<(Step,Error)>}
struct Session{coroutine:Corrutina,exchange:*mut Exchange,checked_ns:u64,
    /// When the changes that wait have to be published.
    due_ns:Option<u64>}
/// A change is on the disk this long after the call that made it, or before
/// if somebody asks with `fsync`. Changes made meanwhile go with it.
const GATHER_NS:u64=5_000_000_000;
/// The kernel logs something every few seconds. Every publication advances
/// indexes of the TPM, which bear a limited number of writes, so the logs wait
/// for another change or for this. A power cut loses them until then.
const LOG_NS:u64=600_000_000_000;
/// No call is answered when the TPM confirmed the root longer ago than this.
/// Each confirmation takes three TPM commands, a few milliseconds each on real
/// hardware, and the caller may be holding the process table.
const CONFIRMED_NS:u64=10_000_000_000;
// The pointers lead to heap that only this session uses, under its lock.
unsafe impl Send for Session{}
static SESSION:spin::Once<spin::Mutex<Session>>=spin::Once::new();

/// Keeps the mount open and runs what each call leaves for it.
struct Serve{link:*mut Cruce,exchange:*mut Exchange}
impl Consumer for Serve{
    type Output=core::convert::Infallible;
    fn consume<D:BlockDevice,A:RootAuthority>(&mut self,storage:&mut Storage<'_,D>,root:&mut A,
        key:&DataKey,slots:u64)->Result<Self::Output,Error>{
        let mut view=RootView::open(storage,root,key,slots).map_err(|_|Error::Authentication)?
            .gather_changes();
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
    run(&mut SESSION.get()?.lock(),GATHER_NS,f)
}
/// For the logs of the kernel: it does not wait for another call, and what it
/// changes is in no hurry. `None`: also when the root is busy.
pub(crate) fn try_with_log<R>(f:impl FnOnce(&mut dyn Root)->R)->Option<R>{
    run(&mut *SESSION.get()?.try_lock()?,LOG_NS,f)
}
/// Called by the scheduler, which holds no lock. Publish what has waited long
/// enough when no call does it on its way.
pub(crate) fn poll(){
    let Some(mut session)=SESSION.get().and_then(|s|s.try_lock()) else{return;};
    if overdue(&session,crate::arch::tsc::now_ns()){run(&mut session,GATHER_NS,|_|());}
}
/// Before the machine goes off. A root that was closed has nothing to save.
pub(crate) fn sync_now(){
    if let Some(Err(e))=with(|root|if root.pending(){root.sync()}else{Ok(())}){
        println!("encrypted root: the last changes were lost: {:?}",e);
    }
    #[cfg(feature="v12-test-encrypted-root")]
    report();
}
fn overdue(session:&Session,now:u64)->bool{
    session.due_ns.is_some_and(|due|now>=due)
}
/// What `f` changes is published in `delay` at the latest.
fn run<R>(session:&mut Session,delay:u64,f:impl FnOnce(&mut dyn Root)->R)->Option<R>{
    #[cfg(feature="v12-test-encrypted-root")]
    let _time=cost::ALL.start();
    let now=crate::arch::tsc::now_ns();
    let stale=now.saturating_sub(session.checked_ns)>=CONFIRMED_NS;
    let overdue=overdue(session,now);
    let (mut f,mut out,mut confirmed,mut pending)=(Some(f),None,false,false);
    // The changes of before that still wait, and whether `f` made any.
    let (mut left,mut changed)=(!overdue,false);
    let mut job=|root:&mut dyn Root|{
        // A refusal closes the mount, and the call then fails by itself.
        if stale{confirmed=root.recheck().is_ok();}
        // If the device has no room now, it is tried again later.
        if overdue{
            #[cfg(feature="v12-test-encrypted-root")]
            let _time=cost::FLUSHES.start();
            let _=root.sync();
            left=root.pending();
        }
        let before=root.changes();
        if let Some(f)=f.take(){out=Some(f(root));}
        changed=root.changes()!=before;
        pending=root.pending();
    };
    let job:&mut (dyn FnMut(&mut dyn Root)+'_)=&mut job;
    // The coroutine takes it and gives it up before this frame goes on.
    let job=unsafe{core::mem::transmute::<*mut (dyn FnMut(&mut dyn Root)+'_),*mut Job>(job)};
    unsafe{(*session.exchange).job=Some(job);}
    session.coroutine.entrar();
    if confirmed{
        session.checked_ns=now;
        #[cfg(feature="v12-test-encrypted-root")]
        cost::CHECKS.fetch_add(1,core::sync::atomic::Ordering::Relaxed);
    }
    let old=if overdue{Some(now+GATHER_NS)}else{session.due_ns}.filter(|_|left);
    let new=Some(now+delay).filter(|_|changed);
    session.due_ns=if pending{old.into_iter().chain(new).min()}else{None};
    out
}

fn mount()->Result<(),(Step,Error)>{
    let checked_ns=crate::arch::tsc::now_ns();
    let exchange=Box::into_raw(Box::new(Exchange{job:None,mounted:false,stopped:None}));
    let mut coroutine=Corrutina::nueva(STACK,serve,exchange);
    coroutine.entrar();
    let (mounted,stopped)=unsafe{((*exchange).mounted,(*exchange).stopped)};
    // A coroutine that stopped is kept as well: it may hold secrets, and
    // freeing its stack would hand them to the next allocation.
    SESSION.call_once(||spin::Mutex::new(Session{coroutine,exchange,checked_ns,due_ns:None}));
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
    #[cfg(feature="v12-test-encrypted-root")]
    let time=cost::ALL.start();
    let mounted=mount();
    #[cfg(feature="v12-test-encrypted-root")]
    {drop(time);cost::show("mount");}
    match mounted{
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

/// Launch `/bin/init` from the encrypted root, without privileges, as on any
/// other v12 root. There is no kernel shell to fall back to: it would sit next
/// to an open root.
pub(crate) fn launch_init()->!{
    match crate::task::spawn("/bin/init","v12-candidate",0){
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

/// What the test reads, when the guest ends.
#[cfg(feature="v12-test-encrypted-root")]
fn report(){
    println!("V12_ENCRYPTED_ROOT_SPACE {:?}",crate::task::v12_io::root_space());
    if let Some(session)=SESSION.get(){
        let session=session.lock();
        println!("V12_ENCRYPTED_ROOT_STACK {}",session.coroutine.usada());
        println!("V12_ENCRYPTED_ROOT_PENDING {}",session.due_ns.is_some());
    }
    cost::show("run");
}
/// The disposable guest ends with its init. Nothing is saved here: the test
/// init sleeps long enough for the timer.
#[cfg(feature="v12-test-encrypted-root")]
pub(crate) fn init_finished(code:u8)->!{
    use crate::qemu::{self,ExitCode};
    report();
    println!("V12_ENCRYPTED_INIT_EXIT {code}");
    qemu::exit(if code==0{ExitCode::Success}else{ExitCode::Failed})
}

/// Where the time of the encrypted root goes, for the test report. What is
/// neither TPM nor disk is decryption and the work on the catalog.
#[cfg(feature="v12-test-encrypted-root")]
pub(crate) mod cost{
    use core::sync::atomic::{AtomicU64,Ordering::Relaxed};
    use crate::arch::tsc::now_ns;
    pub(crate) struct Meter{times:AtomicU64,ns:AtomicU64}
    pub(crate) struct Running{meter:&'static Meter,since:u64}
    pub(crate) static ALL:Meter=Meter::new();
    pub(crate) static TPM:Meter=Meter::new();
    pub(crate) static DISK:Meter=Meter::new();
    pub(crate) static CHECKS:AtomicU64=AtomicU64::new(0);
    pub(crate) static DISK_WRITES:AtomicU64=AtomicU64::new(0);
    pub(crate) static EXTENDS:AtomicU64=AtomicU64::new(0);
    /// Groups published because of their age.
    pub(crate) static FLUSHES:Meter=Meter::new();
    static CHANGES:Meter=Meter::new();
    static CHANGE_TPM:AtomicU64=AtomicU64::new(0);
    static LONGEST:AtomicU64=AtomicU64::new(0);
    /// One call that may change the root, and its part of the TPM commands.
    pub(crate) fn change<R>(f:impl FnOnce()->R)->R{
        let (tpm,since)=(TPM.times.load(Relaxed),now_ns());
        let time=CHANGES.start();
        let out=f();
        drop(time);
        CHANGE_TPM.fetch_add(TPM.times.load(Relaxed)-tpm,Relaxed);
        LONGEST.fetch_max(now_ns().saturating_sub(since)/1000,Relaxed);
        out
    }
    impl Meter{
        const fn new()->Self{Self{times:AtomicU64::new(0),ns:AtomicU64::new(0)}}
        pub(crate) fn start(&'static self)->Running{Running{meter:self,since:now_ns()}}
        fn take(&self)->(u64,u64){(self.times.swap(0,Relaxed),self.ns.swap(0,Relaxed)/1000)}
    }
    impl Drop for Running{
        fn drop(&mut self){
            self.meter.times.fetch_add(1,Relaxed);
            self.meter.ns.fetch_add(now_ns().saturating_sub(self.since),Relaxed);
        }
    }
    pub(super) fn show(stage:&str){
        let ((n,all),(tn,tpm),(dn,disk))=(ALL.take(),TPM.take(),DISK.take());
        crate::println!("V12_ENCRYPTED_COST {stage} calls={n} us={all} tpm={tn} tpm_us={tpm} \
            disk={dn} disk_us={disk} rechecks={}",CHECKS.swap(0,Relaxed));
        let (changes,us)=CHANGES.take();
        crate::println!("V12_ENCRYPTED_CHANGES {stage} calls={changes} us={us} longest_us={} tpm={} \
            disk_writes={} extends={}",LONGEST.swap(0,Relaxed),CHANGE_TPM.swap(0,Relaxed),
            DISK_WRITES.swap(0,Relaxed),EXTENDS.swap(0,Relaxed));
        let (flushes,us)=FLUSHES.take();
        crate::println!("V12_ENCRYPTED_CHANGES {stage} by_age={flushes} us={us}");
    }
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
