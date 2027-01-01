//! The admission coordinator over the same nine-index session. Each of its
//! four selections loses its TPM response once, with a restart in between.
use super::*;
use crate::{block::journal::RootAuthority,encrypted_storage::{Storage,pooled::{
    primary_mount::Consumer,relocation::inventory::{Outcome,Terminal,
        admission::{Admission,Coordinator,Request}}}}};
use block_dev::BlockDevice;
use soso_update_core::txn::TxnId;

const INDEX:u32=0x01501290;
const RELEASE:[u8;32]=[120;32];
const MANIFEST:&[u8]=b"release one";
const OTHER:&[u8]=b"release two";

/// None previews, Some initializes that approved genesis.
struct Genesis{initial:[u8;32],approved:Option<[u8;32]>}
impl SessionConsumer for Genesis{
    type Output=[u8;32];
    fn consume<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,N:NvDigest,S:Slots,
        R:NvDigest,U:Slots>(&mut self,_:&mut Inventory<'_,N,S>,_:&mut Relocation<'_,M,T>,
        pool:&mut P,_:&mut A,selector:&mut Auxiliary<'_,R,U>,_:&DataKey)->Result<[u8;32],Error>{
        match self.approved{
            None=>selector.preview_genesis(pool,self.initial),
            Some(approved)=>selector.initialize(pool,self.initial,approved).map(|()|approved),
        }
    }
}
struct ReadHistory;
impl SessionConsumer for ReadHistory{
    type Output=History;
    fn consume<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,N:NvDigest,S:Slots,
        R:NvDigest,U:Slots>(&mut self,inventory:&mut Inventory<'_,N,S>,_:&mut Relocation<'_,M,T>,
        pool:&mut P,_:&mut A,_:&mut Auxiliary<'_,R,U>,_:&DataKey)->Result<History,Error>{
        inventory.current(pool)
    }
}
/// Test closure only: real ones need the firmware and kernel evidence.
struct Close(Outcome);
impl SessionConsumer for Close{
    type Output=();
    fn consume<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,N:NvDigest,S:Slots,
        R:NvDigest,U:Slots>(&mut self,inventory:&mut Inventory<'_,N,S>,
        location:&mut Relocation<'_,M,T>,pool:&mut P,root:&mut A,_:&mut Auxiliary<'_,R,U>,
        key:&DataKey)->Result<(),Error>{
        let live=root.current()?;
        let transaction=inventory.current(pool)?.pending().ok_or(Error::Authentication)?
            .transaction.anchor.transaction;
        let close=Transition::Close{transaction,
            terminal:Terminal{outcome:self.0,root:live,evidence:[130;32]}};
        let (plan,approved)=inventory.preview(pool,close)?;
        inventory.simulated_close(location,pool,root,key,close,plan,approved)?;
        Ok(())
    }
}
/// What staging does to the admitted root: an ordinary catalog write.
struct Stage(&'static str);
impl Consumer for Stage{
    type Output=();
    fn consume<D:BlockDevice,A:RootAuthority>(&mut self,s:&mut Storage<'_,D>,root:&mut A,
        key:&DataKey,slots:u64)->Result<(),Error>{
        let permissions=sosofs::layout::InodePermissions{uid:0,gid:0,mode:0o640};
        s.create_catalog_file(root,key,1,self.0,permissions,2,b"staged",slots,0)?;
        Ok(())
    }
}

impl Fixture{
    fn open<C:SessionConsumer>(&self,step:&mut C)->Result<C::Output,Error>{
        self.drive(self.socket(),self.image,&self.selector,self.selector_pin,step)
    }
    fn admit(&self,request:Request<'_>)->Admission{
        self.open(&mut Coordinator::new(request,8*BLOCK_SIZE).unwrap()).unwrap()
    }
    /// The answer is already selected: it must not write a byte.
    fn answers(&self,request:Request<'_>,expected:Admission){
        let before=self.bytes();assert_eq!(self.admit(request),expected);
        assert!(self.bytes()==before,"a settled admission wrote to the disk");
    }
    fn cut(&self,request:Request<'_>,index:u32){
        let hit=core::cell::Cell::new(false);
        let transport=LostExtend{inner:self.socket(),index,hit:&hit};
        assert!(self.drive(transport,self.image,&self.selector,self.selector_pin,
            &mut Coordinator::new(request,8*BLOCK_SIZE).unwrap()).is_err());
        assert!(hit.get(),"no response was lost at {index:#x}");
    }
    fn stage(&self,name:&'static str){
        let set=self.set(self.socket());
        let mut clients=core::array::from_fn(|i|self.client(&set,i));
        let mut disk=Image::open(&self.dir.join(self.image),PAGES,false);
        self.profile.with_mount(&mut disk,self.profile.device,self.profile_pin,&mut clients,
            &self.key,&mut Stage(name)).unwrap();
    }
}
fn install(manifest:&[u8])->Request<'_>{Request::Install{manifest,release:RELEASE}}
fn admitted(manifest:&[u8],attempt:u64)->Admission{
    Admission::Admitted{attempt,transaction:TxnId::for_attempt(manifest,attempt).0}
}

#[test]
#[ignore="requires isolated swtpm restart fixture; use scripts/test-swtpm-pool.sh"]
fn swtpm_ota_admission_resumes_after_every_cut(){
    let f=Fixture::new(PathBuf::from(env::var_os("SOSO_SWTPM_FIXTURE_DIR").unwrap()),
        INDEX,"y","admission.img");
    let inventory=f.inventory.authority.definition.index;
    let selector=f.selector.authority.definition.index;
    let first=TxnId::from_manifest(MANIFEST).0;
    match env::var("SOSO_SWTPM_FIXTURE_PHASE").unwrap().as_str(){
        "write"=>{
            assert!(Coordinator::new(install(b""),BLOCK_SIZE).is_err());
            assert!(Coordinator::new(Request::Install{manifest:MANIFEST,release:[0;32]},BLOCK_SIZE).is_err());
            f.provision();
            let initial=f.selector.authority.initial;
            let approved=f.open(&mut Genesis{initial,approved:None}).unwrap();
            f.open(&mut Genesis{initial,approved:Some(approved)}).unwrap();
            f.answers(Request::Resume,Admission::Idle);
            f.cut(install(MANIFEST),inventory); // Begin
            f.cut(install(MANIFEST),selector); // enrollment
        },
        "recover"=>{
            // The boot finishes the copy without knowing the release.
            f.answers(install(OTHER),Admission::Busy{transaction:first});
            f.cut(Request::Resume,selector); // retention receipt
            f.cut(Request::Resume,inventory); // its binding
            f.answers(Request::Resume,Admission::Resumed{transaction:first});
            f.answers(install(MANIFEST),admitted(MANIFEST,0));
            f.answers(Request::Install{manifest:MANIFEST,release:[121;32]},Admission::Busy{transaction:first});
            // Interrupted staging leaves the same admission valid.
            f.stage("first");
            f.answers(install(MANIFEST),admitted(MANIFEST,0));

            // Reverted: the same release comes back as another attempt.
            f.open(&mut Close(Outcome::Reverted)).unwrap();
            f.answers(Request::Resume,Admission::Idle);
            assert_eq!(f.admit(install(MANIFEST)),admitted(MANIFEST,1));
            f.answers(install(MANIFEST),admitted(MANIFEST,1));
            f.stage("second");
            // Confirmed: nothing to repeat, and another release may follow.
            f.open(&mut Close(Outcome::Confirmed)).unwrap();
            f.answers(install(MANIFEST),Admission::Installed{
                transaction:TxnId::for_attempt(MANIFEST,1).0});
            assert_eq!(f.admit(install(OTHER)),admitted(OTHER,0));
            let history=f.open(&mut ReadHistory).unwrap();
            assert_eq!(history.entries().len(),3);
            assert!(history.entries().iter().all(|e|e.retained.is_some()));
        },
        _=>panic!("invalid fixture phase"),
    }
}
