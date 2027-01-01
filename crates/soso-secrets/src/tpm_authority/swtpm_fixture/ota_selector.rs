//! The nine indices of an OTA session, mount, inventory and auxiliary
//! selector, on the emulator. The write phase ends with an enrollment
//! which the TPM selected and whose response was lost; the recover phase
//! settles it after the restart with the very same approved plan.
extern crate std;
#[cfg(feature="a2-confirmation")]
mod admission;
use super::*;
use crate::{block::{DataKey,Layout,RootPin,journal::RootAuthority},
    encrypted_storage::{GenesisRequest,pooled::{
        primary_mount::{Profile,AuthorityPlacement,DOMAINS,DirectCatalogStep,DirectCatalogResult,
            DirectMigrationStep,ota::{Placement,Phase,ResultState,selector::{Selector,SessionConsumer}}},
        relocation::{Config,Relocation,retention::RetainedRoot,
            inventory::{Inventory,History,Transaction,Transition,TransitionPlan,
                auxiliary::{Auxiliary,Identity,Plan,Observation}}}}}};
use soso_storage_pool::{device::lease::DynamicGeometry,commit::authenticated::classified::EncryptedPool};

const INDEX:u32=0x01501280;
// The pool is [16,2064): the selector sits after it, all others before.
const PAGES:u64=2066;
const SELECTOR_SLOT:u64=2064;

#[derive(Clone,Copy)]
enum Step{
    PreviewGenesis,
    Initialize([u8;32]),
    PreviewBegin,
    Begin(Transaction,TransitionPlan,[u8;32]),
    PreviewEnroll,
    Enroll(Plan,[u8;32]),
    Stage,
    PreviewRetention(RetainedRoot),
    SelectRetention(RetainedRoot,Plan,[u8;32]),
    PreviewBind(RetainedRoot),
    Bind(RetainedRoot,TransitionPlan,[u8;32]),
    Inventory,
    Inspect,
}
#[derive(Debug,PartialEq)]
enum Out{
    Done,
    Genesis([u8;32]),
    Begin(Transaction,TransitionPlan,[u8;32]),
    Selector(Plan,[u8;32]),
    Record(RetainedRoot),
    Bind(TransitionPlan,[u8;32]),
    State(RootPin,History,Option<Observation>),
}
impl SessionConsumer for Step{
    type Output=Out;
    fn consume<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,N:NvDigest,S:Slots,
        R:NvDigest,U:Slots>(&mut self,inventory:&mut Inventory<'_,N,S>,
        location:&mut Relocation<'_,M,T>,pool:&mut P,root:&mut A,
        selector:&mut Auxiliary<'_,R,U>,key:&DataKey)->Result<Out,Error>{
        let unused=initial(&PathBuf::from(env::var_os("SOSO_SWTPM_FIXTURE_DIR").unwrap()),"init-x8");
        let live=root.current()?;
        let history=inventory.current(pool)?;
        let pending=history.pending().map(|e|e.transaction);
        let id=||{let t=pending.ok_or(Error::Authentication)?;Identity::new(t.anchor,t.release)};
        Ok(match *self{
            Step::PreviewGenesis=>Out::Genesis(selector.preview_genesis(pool,unused)?),
            Step::Initialize(authorized)=>{selector.initialize(pool,unused,authorized)?;Out::Done},
            Step::PreviewBegin=>{
                let anchor=location.ota_anchor(pool,root,key,[100;32],live)?;
                let transaction=Transaction{anchor,release:[120;32],
                    authorities:selector.authorities(Identity::new(anchor,[120;32])?)?};
                let (plan,authorized)=inventory.preview(pool,Transition::Begin(transaction))?;
                Out::Begin(transaction,plan,authorized)
            },
            Step::Begin(t,plan,authorized)=>{
                inventory.publish(location,pool,root,key,Transition::Begin(t),plan,authorized)?;Out::Done
            },
            Step::PreviewEnroll=>{
                let (plan,approved)=selector.preview_enrollment(pool,inventory,id()?)?;
                Out::Selector(plan,approved)
            },
            Step::Enroll(plan,approved)=>{
                selector.select_enrollment(pool,inventory,id()?,plan,approved)?;Out::Done
            },
            Step::Stage=>Out::Record(selector.stage_retention(inventory,location,pool,root,key,id()?,
                pending.ok_or(Error::Authentication)?.anchor.commitment()?,8*BLOCK_SIZE)?),
            Step::PreviewRetention(record)=>{
                let (plan,approved)=selector.preview_retention(inventory,location,pool,root,key,id()?,record)?;
                Out::Selector(plan,approved)
            },
            Step::SelectRetention(record,plan,approved)=>{
                selector.select_retention(inventory,location,pool,root,key,id()?,record,plan,approved)?;
                Out::Done
            },
            Step::PreviewBind(record)=>{
                let (plan,authorized)=inventory.preview(pool,Transition::BindRetention(record))?;
                Out::Bind(plan,authorized)
            },
            Step::Bind(record,plan,authorized)=>{
                selector.bind_retention(inventory,location,pool,root,key,id()?,record,plan,authorized)?;
                Out::Done
            },
            Step::Inventory=>Out::State(live,history,None),
            Step::Inspect=>{
                let o=selector.observe(pool,id()?,Domain::OtaRetention)?;
                Out::State(live,history,Some(o))
            },
        })
    }
}

struct Fixture{
    dir:PathBuf,prefix:&'static str,image:&'static str,key:DataKey,
    profile:Profile,profile_pin:[u8;32],
    inventory:Placement,inventory_pin:[u8;32],
    selector:Selector,selector_pin:[u8;32],
}
impl Fixture{
    /// Each test owns nine indices, their files and its disk image.
    fn new(dir:PathBuf,index:u32,prefix:&'static str,image:&'static str)->Self{
        let identity=bytes32(&dir,"identity");
        let request=GenesisRequest{device:[2;16],binding:[3;32],key_epoch:1,
            layout:Layout::Pairs,physical_blocks:64};
        let authority=|i:u32,domain:Domain,slot_start:u64|AuthorityPlacement{
            definition:definition(index+i,domain,identity),slot_start,
            initial:initial(&dir,&std::format!("init-{prefix}{i}"))};
        let profile=Profile{device:bytes32(&dir,"pool-device"),
            geometry:DynamicGeometry::new(PAGES,(16,2048),(0,2)).unwrap(),
            config:Config{source:[0;32],pool:[5;32],request,guarantee:64,floor:0},
            transaction:[6;32],
            authorities:core::array::from_fn(|i|authority(i as u32,DOMAINS[i],2*i as u64))};
        let inventory=Placement{authority:authority(7,Domain::OtaInventory,14)};
        let selector=Selector{authority:authority(8,Domain::OtaAuxiliary,SELECTOR_SLOT)};
        let key=DataKey::swtpm_fixture_key(request.device,request.binding,1,
            Zeroizing::new(bytes32(&dir,"data-key"))).unwrap();
        let profile_pin=profile.commitment().unwrap();
        let inventory_pin=inventory.commitment(&profile).unwrap();
        let selector_pin=selector.commitment(&profile,&inventory,inventory_pin).unwrap();
        Self{dir,prefix,image,key,profile,profile_pin,inventory,inventory_pin,selector,selector_pin}
    }
    fn socket(&self)->Socket{Socket{path:self.dir.join("tpm.sock"),fenced:false}}
    fn set<T:Transport>(&self,transport:T)->TransportSet<T>{
        let mut all:Vec<Definition>=self.profile.authorities.iter().map(|p|p.definition.clone()).collect();
        all.push(self.inventory.authority.definition.clone());
        all.push(self.selector.authority.definition.clone());
        TransportSet::new(transport,all).unwrap()
    }
    fn client<'s,T:Transport>(&self,set:&'s TransportSet<T>,i:usize)->Client<Channel<'s,T>>{
        let p=match i{7=>&self.inventory.authority,8=>&self.selector.authority,_=>&self.profile.authorities[i]};
        let (channel,definition)=set.take(&p.definition).unwrap();
        Client::new(channel,definition,Zeroizing::new(bytes32(&self.dir,&std::format!("auth-{}{i}",self.prefix)))).unwrap()
    }
    fn session<T:Transport>(&self,transport:T,image:&str,selector:&Selector,selector_pin:[u8;32],
        mut step:Step)->Result<Out,Error>{self.drive(transport,image,selector,selector_pin,&mut step)}
    fn drive<T:Transport,C:SessionConsumer>(&self,transport:T,image:&str,selector:&Selector,
        selector_pin:[u8;32],step:&mut C)->Result<C::Output,Error>{
        let set=self.set(transport);
        let mut clients=core::array::from_fn(|i|self.client(&set,i));
        let mut inventory=self.client(&set,7);
        let mut auxiliary=self.client(&set,8);
        let mut disk=Image::open(&self.dir.join(image),PAGES,false);
        let result=self.profile.with_ota_session(&mut disk,self.profile.device,self.profile_pin,
            &mut clients,&self.key,&self.inventory,self.inventory_pin,&mut inventory,
            selector,selector_pin,&mut auxiliary,step);
        result
    }
    fn on(&self,image:&str,step:Step)->Result<Out,Error>{
        self.session(self.socket(),image,&self.selector,self.selector_pin,step)
    }
    fn run(&self,step:Step)->Out{self.on(self.image,step).unwrap()}
    fn bytes(&self)->Vec<u8>{fs::read(self.dir.join(self.image)).unwrap()}
    /// Runs without changing a byte: a preview, a readback or a retry.
    fn settled(&self,step:Step)->Out{
        let before=self.bytes();let out=self.run(step);
        assert!(self.bytes()==before,"the settled step wrote to the disk");out
    }
    fn refused(&self,step:Step){
        let before=self.bytes();assert!(self.on(self.image,step).is_err());
        assert!(self.bytes()==before,"the refused step wrote to the disk");
    }
    /// The TPM extends the index, and its response never arrives.
    fn lose(&self,step:Step,index:u32){
        let hit=core::cell::Cell::new(false);
        let transport=LostExtend{inner:self.socket(),index,hit:&hit};
        assert!(self.session(transport,self.image,&self.selector,self.selector_pin,step).is_err());
        assert!(hit.get(),"no response was lost at {index:#x}");
    }
    fn provision(&self){
        let p=&self.profile;let pin=self.profile_pin;let key=&self.key;
        let mut disk=Image::open(&self.dir.join(self.image),PAGES,true);
        let set=self.set(self.socket());
        let mut clients=core::array::from_fn(|i|self.client(&set,i));
        let mut nv=self.client(&set,7);
        let permissions=sosofs::layout::InodePermissions{uid:0,gid:0,mode:0o755};
        let (_,genesis)=p.preview_empty_map().unwrap();
        p.initialize_empty_map(&mut disk,p.device,pin,genesis,&mut clients).unwrap();
        let prepared=p.prepare_direct_catalog(&mut disk,p.device,pin,&mut clients,key,permissions).unwrap();
        let (mut plan,reserved)=(prepared.plan,prepared.reservation);
        p.direct_catalog(&mut disk,p.device,pin,&mut clients,key,&mut plan,permissions,
            DirectCatalogStep::Reserve{authorized:reserved}).unwrap();
        let DirectCatalogResult::Placement(placement)=p.direct_catalog(&mut disk,p.device,pin,&mut clients,
            key,&mut plan,permissions,DirectCatalogStep::RecoverReservation{authorized:reserved}).unwrap()
            else{panic!("placement expected");};
        let DirectCatalogResult::Selected(root)=p.direct_catalog(&mut disk,p.device,pin,&mut clients,
            key,&mut plan,permissions,DirectCatalogStep::ResumePlacement{placement,
                authorized:placement.commitment(p).unwrap()}).unwrap() else{panic!("root expected");};
        let plan=p.direct_primary_migration(&mut disk,p.device,pin,&mut clients,key,
            DirectMigrationStep::Preview{root}).unwrap();
        let authorized=plan.commitment(p).unwrap();
        p.direct_primary_migration(&mut disk,p.device,pin,&mut clients,key,
            DirectMigrationStep::Resume{plan,authorized}).unwrap();
        p.direct_initial_retention(&mut disk,p.device,pin,&mut clients,key,plan,authorized,
            plan.anchor.commitment().unwrap(),8*BLOCK_SIZE).unwrap();
        let mut phase=|phase|p.ota_inventory_phase(&mut disk,p.device,pin,&mut clients,key,
            &self.inventory,self.inventory_pin,&mut nv,phase).unwrap();
        let ResultState::Genesis(authorized)=phase(Phase::PreviewGenesis)
            else{panic!("inventory genesis expected");};
        phase(Phase::Initialize{authorized});
    }
    /// The approved plan outlives the process, as a real coordinator's.
    fn save(&self,plan:Plan,approved:[u8;32]){
        let mut bytes=Vec::new();
        for x in [plan.prior,plan.next,plan.operation,plan.inventory,approved]{bytes.extend_from_slice(&x);}
        persist(&self.dir,"selector-enroll-plan",&bytes).unwrap();
    }
    fn saved(&self)->Step{
        let b=fs::read(self.dir.join("selector-enroll-plan")).unwrap();assert_eq!(b.len(),160);
        let at=|i:usize|b[32*i..32*i+32].try_into().unwrap();
        Step::Enroll(Plan{prior:at(0),next:at(1),operation:at(2),inventory:at(3)},at(4))
    }
}

#[test]
#[ignore="requires isolated swtpm restart fixture; use scripts/test-swtpm-pool.sh"]
fn swtpm_ota_selector_survives_restart(){
    let f=Fixture::new(PathBuf::from(env::var_os("SOSO_SWTPM_FIXTURE_DIR").expect("isolated fixture directory")),
        INDEX,"x","selector.img");
    match env::var("SOSO_SWTPM_FIXTURE_PHASE").unwrap().as_str(){
        "write"=>write(&f),"recover"=>recover(&f),_=>panic!("invalid fixture phase"),
    }
}

fn write(f:&Fixture){
    f.provision();
    // No slot pair of the baseline, the inventory or the pool, and no
    // index already in use, can hold the selector.
    for slot in [0,12,14,15,16,2063,2065]{
        let mut s=f.selector.clone();s.authority.slot_start=slot;
        assert!(s.commitment(&f.profile,&f.inventory,f.inventory_pin).is_err(),"slot {slot}");
    }
    for p in [&f.profile.authorities[1],&f.inventory.authority]{
        let mut s=f.selector.clone();
        s.authority.definition=Definition{domain:Domain::OtaAuxiliary,..p.definition.clone()};
        assert!(s.commitment(&f.profile,&f.inventory,f.inventory_pin).is_err());
    }
    assert!(f.selector.commitment(&f.profile,&f.inventory,[9;32]).is_err());
    let before=f.bytes();
    assert!(f.session(f.socket(),"selector.img",&f.selector,[9;32],Step::Inventory).is_err());
    assert!(f.bytes()==before);

    let index=f.selector.authority.definition.index;
    f.refused(Step::PreviewEnroll);
    let Out::Genesis(genesis)=f.settled(Step::PreviewGenesis) else{panic!("genesis expected");};
    f.refused(Step::Initialize([9;32]));
    f.lose(Step::Initialize(genesis),index);
    assert_eq!(f.settled(Step::Initialize(genesis)),Out::Done);
    persist(&f.dir,"selector-genesis",&genesis).unwrap();

    let Out::Begin(t,plan,authorized)=f.settled(Step::PreviewBegin) else{panic!("begin expected");};
    f.run(Step::Begin(t,plan,authorized));
    // Kept to present its selector slots again after the restart.
    fs::copy(f.dir.join("selector.img"),f.dir.join("selector-before-enroll.img")).unwrap();
    let Out::Selector(plan,approved)=f.settled(Step::PreviewEnroll) else{panic!("plan expected");};
    f.refused(Step::Enroll(plan,[9;32]));
    f.save(plan,approved);
    f.lose(Step::Enroll(plan,approved),index);
}

fn recover(f:&Fixture){
    let index=f.selector.authority.definition.index;
    // Selected before the restart: the same plan only confirms it.
    assert_eq!(f.settled(f.saved()),Out::Done);
    f.refused(Step::Initialize(bytes32(&f.dir,"selector-genesis")));
    let Out::State(root,history,Some(o))=f.settled(Step::Inspect) else{panic!("state expected");};
    assert_eq!((o.pin.revision,&o.checkpoint),(0,&None));
    assert_eq!(history.pending().unwrap().transaction.authorities[0],o.pin.binding);

    // Put back only the older slots of the selector. Every other
    // authority still opens, and the TPM refuses just that one.
    let stale=|from:&str,name:&str|{
        let old=fs::read(f.dir.join(from)).unwrap();let mut mixed=f.bytes();
        let at=SELECTOR_SLOT as usize*BLOCK_SIZE;
        assert!(mixed[at..]!=old[at..]);mixed[at..].copy_from_slice(&old[at..]);
        persist(&f.dir,name,&mixed).unwrap();
        assert!(matches!(f.on(name,Step::Inventory).unwrap(),Out::State(..)));
        assert!(f.on(name,Step::Inspect).is_err());
        assert!(f.on(name,Step::PreviewGenesis).is_err());
        assert!(fs::read(f.dir.join(name)).unwrap()==mixed);
    };
    stale("selector-before-enroll.img","selector-stale-enroll.img");
    // The whole older disk does not open at all.
    assert!(f.on("selector-before-enroll.img",Step::Inventory).is_err());

    // The restarted index keeps working: retain the copy and bind it.
    let Out::Record(record)=f.run(Step::Stage) else{panic!("record expected");};
    f.refused(Step::PreviewEnroll);
    let Out::Selector(plan,approved)=f.settled(Step::PreviewRetention(record)) else{panic!("plan expected");};
    fs::copy(f.dir.join("selector.img"),f.dir.join("selector-before-retention.img")).unwrap();
    f.lose(Step::SelectRetention(record,plan,approved),index);
    assert_eq!(f.settled(Step::SelectRetention(record,plan,approved)),Out::Done);
    stale("selector-before-retention.img","selector-stale-retention.img");
    let Out::Bind(plan,authorized)=f.settled(Step::PreviewBind(record)) else{panic!("bind expected");};
    f.lose(Step::Bind(record,plan,authorized),f.inventory.authority.definition.index);
    assert_eq!(f.settled(Step::Bind(record,plan,authorized)),Out::Done);
    let Out::State(live,history,Some(o))=f.settled(Step::Inspect) else{panic!("state expected");};
    assert_eq!(live,root);assert_eq!(o.pin.revision,1);
    assert_eq!(history.pending().unwrap().retained,Some(record));
}
