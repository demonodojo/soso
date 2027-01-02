//! Run only through scripts/test-swtpm-pool.sh on an isolated emulator.
//! The provisioning process pins the NV definition and random test auth.
//! Tests host transport, independent custody provisioning and persistence;
//! not a QEMU/physical namespace accreditation.
extern crate std;
use super::*;
use crate::nv_checkpoint::{self,Checkpoint,Slots};
use block_dev::BLOCK_SIZE;
use std::{env,fs::{self,File,OpenOptions},io::{Read,Write,Seek,SeekFrom},
    os::unix::net::UnixStream,path::{Path,PathBuf},time::Duration};

struct Socket{path:PathBuf,fenced:bool}
impl Transport for Socket{
    fn exchange(&mut self,command:&[u8],response:&mut [u8])->Result<usize,Error>{
        let result=(||{
            if self.fenced || command.len()<10 || command.len()>tpm::MAX_MESSAGE{
                return Err(Error::Authentication);
            }
            // One complete command per connection; never reconnect to
            // retry a failed or incomplete response.
            let mut socket=UnixStream::connect(&self.path).map_err(|_|Error::Authentication)?;
            socket.set_read_timeout(Some(Duration::from_secs(10))).map_err(|_|Error::Authentication)?;
            socket.set_write_timeout(Some(Duration::from_secs(10))).map_err(|_|Error::Authentication)?;
            socket.write_all(command).map_err(|_|Error::Authentication)?;
            let header=response.get_mut(..10).ok_or(Error::InvalidContext)?;
            socket.read_exact(header).map_err(|_|Error::Authentication)?;
            let n=u32::from_be_bytes(header[2..6].try_into().unwrap()) as usize;
            if n<10 || n>response.len() || n>tpm::MAX_MESSAGE{return Err(Error::Authentication);}
            socket.read_exact(&mut response[10..n]).map_err(|_|Error::Authentication)?;
            Ok(n)
        })();if result.is_err(){self.fenced=true;}result
    }
    fn fence(&mut self){self.fenced=true;}
}

struct DiskSlots(File);
impl DiskSlots{
    fn open(path:&Path,create:bool)->Self{
        let mut options=OpenOptions::new();options.read(true).write(true);
        if create{options.create_new(true);}
        let file=options.open(path).unwrap();
        if create{file.set_len((2*BLOCK_SIZE) as u64).unwrap();file.sync_all().unwrap();}
        assert_eq!(file.metadata().unwrap().len(),(2*BLOCK_SIZE) as u64);
        Self(file)
    }
}
impl Slots for DiskSlots{
    fn read(&mut self,slot:u8)->Result<[u8;BLOCK_SIZE],Error>{
        if slot>1{return Err(Error::InvalidContext);}
        let mut bytes=[0;BLOCK_SIZE];
        self.0.seek(SeekFrom::Start(u64::from(slot)*BLOCK_SIZE as u64)).map_err(|_|Error::Authentication)?;
        self.0.read_exact(&mut bytes).map_err(|_|Error::Authentication)?;
        Ok(bytes)
    }
    fn write(&mut self,slot:u8,bytes:&[u8;BLOCK_SIZE])->Result<(),Error>{
        if slot>1{return Err(Error::InvalidContext);}
        self.0.seek(SeekFrom::Start(u64::from(slot)*BLOCK_SIZE as u64)).map_err(|_|Error::Authentication)?;
        self.0.write_all(bytes).map_err(|_|Error::Authentication)
    }
    fn flush(&mut self)->Result<(),Error>{self.0.sync_all().map_err(|_|Error::Authentication)}
}

fn definition(index:u32,domain:Domain,identity:[u8;32])->Definition{
    // Compute the exact Name from independently specified TPMS_NV_PUBLIC
    // (not from NV_ReadPublic). WRITTEN is set by the provisioning extend.
    let attributes=nv::AUTHREAD|nv::WRITTEN|(1<<2)|0x40;
    let mut raw=[0;14];raw[..4].copy_from_slice(&index.to_be_bytes());
    raw[4..6].copy_from_slice(&nv::SHA256.to_be_bytes());
    raw[6..10].copy_from_slice(&attributes.to_be_bytes());
    raw[12..14].copy_from_slice(&32u16.to_be_bytes());
    let mut name=[0;34];name[..2].copy_from_slice(&nv::SHA256.to_be_bytes());
    name[2..].copy_from_slice(&digest(&raw));
    Definition{device:[2;16],tpm_identity:identity,domain,index,name,attributes,policy:Vec::new()}
}
fn bytes32(dir:&Path,name:&str)->[u8;32]{fs::read(dir.join(name)).unwrap().try_into().unwrap()}
fn initial(dir:&Path,name:&str)->[u8;32]{
    let mut input=[0;64];input[32..].copy_from_slice(&bytes32(dir,name));digest(&input)
}

#[test]
#[ignore="requires isolated swtpm restart fixture; use scripts/test-swtpm-pool.sh"]
fn swtpm_independent_nv_journals_survive_restart(){
    let dir=PathBuf::from(env::var_os("SOSO_SWTPM_FIXTURE_DIR").expect("isolated fixture directory"));
    let phase=env::var("SOSO_SWTPM_FIXTURE_PHASE").unwrap();
    let create=match phase.as_str(){"write"=>true,"recover"=>false,_=>panic!("invalid fixture phase")};
    let identity=bytes32(&dir,"identity");
    let a=definition(0x01501234,Domain::DynamicPool,identity);
    let b=definition(0x01501235,Domain::OtaRestore,identity);
    let set=TransportSet::new(Socket{path:dir.join("tpm.sock"),fenced:false},alloc::vec![a.clone(),b.clone()]).unwrap();
    let (channel,a_def)=set.take(&a).unwrap();
    let (channel_b,b_def)=set.take(&b).unwrap();
    // Raw auth is private and used only by this isolated wire fixture.
    let mut ca=Client::new(channel,a_def,Zeroizing::new(bytes32(&dir,"auth-a"))).unwrap();
    let mut cb=Client::new(channel_b,b_def,Zeroizing::new(bytes32(&dir,"auth-b"))).unwrap();
    let mut sa=DiskSlots::open(&dir.join("slots-a"),create);
    let mut sb=DiskSlots::open(&dir.join("slots-b"),create);
    let mut ja=nv_checkpoint::Journal::new(&mut ca,&mut sa,Domain::DynamicPool,a.binding().unwrap()).unwrap();
    let mut jb=nv_checkpoint::Journal::new(&mut cb,&mut sb,Domain::OtaRestore,b.binding().unwrap()).unwrap();
    let av1=Checkpoint{revision:1,payload:alloc::vec![1,2]};
    let av2=Checkpoint{revision:2,payload:alloc::vec![3,4]};
    let bv1=Checkpoint{revision:1,payload:alloc::vec![5,6]};
    if create{
        ja.initialize(initial(&dir,"init-a"),&av1).unwrap();
        jb.initialize(initial(&dir,"init-b"),&bv1).unwrap();
        ja.compare_exchange(&av1,&av2).unwrap();
    }
    assert_eq!(ja.current().unwrap(),av2);
    assert_eq!(jb.current().unwrap(),bv1);
    // Duplicate logical leases are rejected; changing A never changes B.
    assert!(set.take(&a).is_err());
    assert!(set.take(&b).is_err());
}

/// File-backed disposable block namespace. All regions, including NV
/// checkpoints, are in this same image; the TPM state is separate.
struct Image{file:File,blocks:u64}
impl Image{
    fn open(path:&Path,blocks:u64,create:bool)->Self{
        let mut options=OpenOptions::new();options.read(true).write(true);
        if create{options.create_new(true);}
        let file=options.open(path).unwrap();
        if create{file.set_len(blocks*BLOCK_SIZE as u64).unwrap();file.sync_all().unwrap();}
        assert!(file.metadata().unwrap().is_file());
        assert_eq!(file.metadata().unwrap().len(),blocks*BLOCK_SIZE as u64);
        Self{file,blocks}
    }
}
impl block_dev::BlockDevice for Image{
    fn block_count(&self)->u64{self.blocks}
    fn read_block(&mut self,n:u64,out:&mut block_dev::Block)->Result<(),block_dev::BlockError>{
        if n>=self.blocks{return Err(block_dev::BlockError::OutOfRange);}
        self.file.seek(SeekFrom::Start(n*BLOCK_SIZE as u64)).and_then(|_|self.file.read_exact(out))
            .map_err(|_|block_dev::BlockError::Io)
    }
    fn write_block(&mut self,n:u64,bytes:&block_dev::Block)->Result<(),block_dev::BlockError>{
        if n>=self.blocks{return Err(block_dev::BlockError::OutOfRange);}
        self.file.seek(SeekFrom::Start(n*BLOCK_SIZE as u64)).and_then(|_|self.file.write_all(bytes))
            .map_err(|_|block_dev::BlockError::Io)
    }
    fn flush(&mut self)->Result<(),block_dev::BlockError>{
        self.file.sync_all().map_err(|_|block_dev::BlockError::Io)
    }
}

// A real emulator command succeeds, but its response is discarded.
// The client must fence the entire transport and reopen before retry.
// Test only: never inject errors into an installed TPM.
struct LostExtend<'a>{inner:Socket,index:u32,hit:&'a core::cell::Cell<bool>}
impl Transport for LostExtend<'_>{
    fn exchange(&mut self,command:&[u8],response:&mut [u8])->Result<usize,Error>{
        let n=self.inner.exchange(command,response)?;
        if command.len()>=18 && command[6..10]==0x136u32.to_be_bytes() &&
            command[10..14]==self.index.to_be_bytes() &&
            command[14..18]==self.index.to_be_bytes() && response[6..10]==[0;4]{
            self.hit.set(true);self.inner.fence();return Err(Error::Authentication);
        }
        Ok(n)
    }
    fn fence(&mut self){self.inner.fence();}
}
// Persist candidates in the private fixture directory; never
// manufacture an authorization from a rollback of the payload.
fn persist(dir:&Path,name:&str,bytes:&[u8])->Result<(),Error>{
    let mut f=OpenOptions::new().create_new(true).write(true)
        .open(dir.join(name)).map_err(|_|Error::Authentication)?;
    f.write_all(bytes).map_err(|_|Error::Authentication)?;
    f.sync_all().map_err(|_|Error::Authentication)?;
    File::open(dir).and_then(|d|d.sync_all()).map_err(|_|Error::Authentication)?;
    Ok(())
}

// Cuts either the write of one block or the flush which follows it.
struct Cut<'a>{disk:&'a mut Image,target:u64,flush_cut:bool,armed:bool,hit:bool}
impl block_dev::BlockDevice for Cut<'_>{
    fn block_count(&self)->u64{block_dev::BlockDevice::block_count(&*self.disk)}
    fn read_block(&mut self,n:u64,out:&mut block_dev::Block)->Result<(),block_dev::BlockError>{
        block_dev::BlockDevice::read_block(&mut *self.disk,n,out)
    }
    fn write_block(&mut self,n:u64,b:&block_dev::Block)->Result<(),block_dev::BlockError>{
        if n==self.target{
            if !self.flush_cut{self.hit=true;return Err(block_dev::BlockError::Io);}
            self.armed=true;
        }
        block_dev::BlockDevice::write_block(&mut *self.disk,n,b)
    }
    fn flush(&mut self)->Result<(),block_dev::BlockError>{
        if self.armed{self.hit=true;return Err(block_dev::BlockError::Io);}
        block_dev::BlockDevice::flush(&mut *self.disk)
    }
}

// Legacy disposable catalog genesis, retained for the separate
// seven-index raw-relocation compatibility fixture.
fn seed_primary_catalog(profile:&crate::encrypted_storage::pooled::primary_mount::Profile,
    disk:&mut Image,clients:&mut [Client<Channel<'_,Socket>>;7],key:&crate::block::DataKey){
    use crate::{block::{RootPin,RootCommitment,journal::RootAuthority},
        encrypted_storage::{self,Storage,Geometry,GenesisRequest,GenesisAuthority,
            pooled::{primary_mount::DOMAINS,relocation::{Relocation,retention::Retention}}}};
    use block_dev::MemBlockDevice;
    use soso_storage_pool::{device::lease::DeviceLease,
        commit::authenticated::dynamic::{Dynamic,primary::Primary}};
    use sosofs::layout::InodePermissions;
    let config=profile.config;let request=config.request;let device=profile.device;
    let start=profile.geometry.data_start();let blocks=profile.geometry.data_blocks();
    let pages=profile.geometry.device_blocks();
    let slots=Geometry::with_layout(request.physical_blocks,request.layout).unwrap().slots();
    let permissions=InodePermissions{uid:0,gid:0,mode:0o755};
    // Exercise the same independently authorized first payload step
    // used by offline NVMe provisioning, with actual swtpm clients.
    let profile_pin=profile.commitment().unwrap();
    let (_,genesis)=profile.preview_empty_map().unwrap();
    profile.initialize_empty_map(disk,device,profile_pin,genesis,clients).unwrap();
    // An already selected genesis is verified, not published again.
    profile.initialize_empty_map(disk,device,profile_pin,genesis,clients).unwrap();
    // Only the raw scratch genesis in this fixture uses a zero floor.
    // The returned pooled mount obtains its floor from the authenticated
    // physical allocation and delegates root CAS to the real TPM.
    struct ScratchRoot<A>(A);
    impl<A:RootAuthority> RootAuthority for ScratchRoot<A>{
        fn current(&mut self)->Result<RootPin,Error>{self.0.current()}
        fn compare_exchange(&mut self,old:RootPin,next:RootPin)->Result<(),Error>{
            self.0.compare_exchange(old,next)
        }
        fn physical_floor(&mut self,_:RootCommitment,_:u64)->Result<u64,Error>{Ok(0)}
    }
    impl<A:GenesisAuthority> GenesisAuthority for ScratchRoot<A>{
        fn authorize_empty(&mut self,r:GenesisRequest)->Result<(),Error>{self.0.authorize_empty(r)}
        fn genesis_floor(&mut self,_:GenesisRequest)->Result<u64,Error>{Ok(0)}
        fn initialize(&mut self,r:GenesisRequest,p:RootPin)->Result<(),Error>{self.0.initialize(r,p)}
    }
    {
        {
            let mut lease=DeviceLease::new(disk,pages).unwrap();
            let (region,mut ms,regions)=lease.split_primary(profile.geometry,&[(2,2),(4,2),(6,2),
                (8,2),(10,2),(12,2)]).unwrap();
            let [mut rs,mut ls,mut ts,_,_,_]=regions.try_into().ok().unwrap();
            let [map_nv,root_nv,location_nv,retention_nv,_,_,_]=clients;
            let mut map_slots=nv_checkpoint::BlockSlots::new(&mut ms).unwrap();
            let j=nv_checkpoint::Journal::new(map_nv,&mut map_slots,DOMAINS[0],
                profile.authorities[0].definition.binding().unwrap()).unwrap();
            let auth=crate::nv_dynamic::Authority::new(j,device,config.pool,start,blocks).unwrap();
            let mut pool=Dynamic::open_leased(region,auth,device,config.pool,pages,start,blocks).unwrap();
            let mut root_slots=nv_checkpoint::BlockSlots::new(&mut rs).unwrap();
            let j=nv_checkpoint::Journal::new(root_nv,&mut root_slots,DOMAINS[1],
                profile.authorities[1].definition.binding().unwrap()).unwrap();
            let mut root=ScratchRoot(crate::nv_root::Authority::new(j,
                crate::nv_root::Config{request,initial:profile.authorities[1].initial}).unwrap());
            let mut raw=MemBlockDevice::new(request.physical_blocks);
            encrypted_storage::provision_empty_catalog(&mut raw,&mut root,key,request,slots,permissions).unwrap();
            {
                let mut s=Storage::attach_current(&mut raw,&mut root).unwrap();
                s.create_catalog_file(&mut root,key,1,"persistent",permissions,1,b"before restart",slots,0).unwrap();
            }
            let pin=root.current().unwrap();
            let mut location_slots=nv_checkpoint::BlockSlots::new(&mut ls).unwrap();
            let j=nv_checkpoint::Journal::new(location_nv,&mut location_slots,DOMAINS[2],
                profile.authorities[2].definition.binding().unwrap()).unwrap();
            let mut relocation=Relocation::new(j,config).unwrap();
            let prepared=Relocation::<Client<Channel<'_,Socket>>,
                nv_checkpoint::BlockSlots<'_,soso_storage_pool::device::lease::Region<'_,'_,Image>>>
                ::prepare_raw(config,pin).unwrap();
            relocation.initialize_raw(profile.authorities[2].initial,prepared,pin).unwrap();
            relocation.migrate_batched(&mut pool,&mut raw,config.source,&mut root,key,8*BLOCK_SIZE).unwrap();
            let mut retention_slots=nv_checkpoint::BlockSlots::new(&mut ts).unwrap();
            let j=nv_checkpoint::Journal::new(retention_nv,&mut retention_slots,DOMAINS[3],
                profile.authorities[3].definition.binding().unwrap()).unwrap();
            let mut retention=Retention::new(j,config,profile.transaction).unwrap();
            let anchor=relocation.ota_anchor(&mut pool,&mut root,key,profile.transaction,pin).unwrap();
            retention.capture(&mut relocation,&mut pool,&mut root,key,profile.authorities[3].initial,
                anchor,anchor.commitment().unwrap(),8*BLOCK_SIZE).unwrap();
            let next=pool.preview_primary_migration().unwrap();
            pool.migrate_primary(digest(&next.encode().unwrap())).unwrap();
        }
        // Complete the independently journaled legacy-role migration
        // before any guarded writer is allowed. All slots share the
        // same namespace lease and use actual swtpm-selected journals.
        {
            let mut lease=DeviceLease::new(disk,pages).unwrap();
            let (region,mut ms,regions)=lease.split_primary(profile.geometry,&[(2,2),(4,2),(6,2),
                (8,2),(10,2),(12,2)]).unwrap();
            let [mut rs,mut ls,mut ts,_,_,mut js]=regions.try_into().ok().unwrap();
            let [map_nv,root_nv,location_nv,retention_nv,_,_,role_nv]=clients;
            macro_rules! journal{
                ($nv:ident,$slots:ident,$i:expr)=>{
                    nv_checkpoint::Journal::new($nv,&mut $slots,DOMAINS[$i],
                        profile.authorities[$i].definition.binding().unwrap()).unwrap()
                }
            }
            let mut ms=nv_checkpoint::BlockSlots::new(&mut ms).unwrap();
            let mut rs=nv_checkpoint::BlockSlots::new(&mut rs).unwrap();
            let mut ls=nv_checkpoint::BlockSlots::new(&mut ls).unwrap();
            let mut ts=nv_checkpoint::BlockSlots::new(&mut ts).unwrap();
            let mut js=nv_checkpoint::BlockSlots::new(&mut js).unwrap();
            let map=crate::nv_dynamic::Authority::new(journal!(map_nv,ms,0),device,config.pool,start,blocks).unwrap();
            let mut pool=Primary::open_leased(region,map,device,config.pool,pages,start,blocks).unwrap();
            let mut root=crate::nv_root::Authority::new(journal!(root_nv,rs,1),
                crate::nv_root::Config{request,initial:profile.authorities[1].initial}).unwrap();
            let mut relocation=Relocation::new(journal!(location_nv,ls,2),config).unwrap();
            let mut retention=Retention::new(journal!(retention_nv,ts,3),config,profile.transaction).unwrap();
            let mut role=journal!(role_nv,js,6);
            let plan=retention.preview_legacy_role(&mut relocation,&mut pool,&mut root,key,role.binding()).unwrap();
            retention.record_legacy_role(&mut relocation,&mut pool,&mut root,key,&mut role,
                profile.authorities[6].initial,plan.commitment(config).unwrap()).unwrap();
            assert_eq!(retention.finish_legacy_role(&mut relocation,&mut pool,&mut root,key,&mut role).unwrap(),plan);
        }
    }
}

#[test]
#[ignore="requires isolated swtpm restart fixture; use scripts/test-swtpm-pool.sh"]
fn swtpm_primary_guarded_catalog_survives_restart(){
    use crate::{block::{DataKey,Layout,RootPin,RootCommitment,journal::RootAuthority},
        encrypted_storage::{self,Storage,GenesisRequest,GenesisAuthority,
            pooled::{primary_mount::{Profile,AuthorityPlacement,Consumer,DOMAINS},
                relocation::{Config,Relocation,retention::Retention}}}};
    use block_dev::{BlockDevice,MemBlockDevice};
    use soso_storage_pool::{Allocator,device::lease::{DeviceLease,DynamicGeometry},
        commit::authenticated::dynamic::{self,Dynamic,primary::Primary}};
    use sosofs::{layout::InodePermissions,permissions::Identity};
    const START:u64=16;const BLOCKS:u64=512;const PAGES:u64=528;
    let dir=PathBuf::from(env::var_os("SOSO_SWTPM_FIXTURE_DIR").expect("isolated fixture directory"));
    let phase=env::var("SOSO_SWTPM_FIXTURE_PHASE").unwrap();
    let create=match phase.as_str(){"write"=>true,"recover"=>false,_=>panic!("invalid fixture phase")};
    let identity=bytes32(&dir,"identity");
    let request=GenesisRequest{device:[2;16],binding:[3;32],key_epoch:1,
        layout:Layout::Pairs,physical_blocks:64};
    let config=Config{source:[4;32],pool:[5;32],request,guarantee:64,floor:0};
    let device=bytes32(&dir,"pool-device");
    let authorities=core::array::from_fn(|i|AuthorityPlacement{
        definition:definition(0x01501240+i as u32,DOMAINS[i],identity),
        slot_start:2*i as u64,initial:initial(&dir,&std::format!("init-p{i}"))});
    let profile=Profile{device,geometry:DynamicGeometry::new(PAGES,(START,BLOCKS),(0,2)).unwrap(),
        config,transaction:[6;32],authorities};
    // In the disposable fixture, independent random test provisioning
    // material is a separate file. Production must use hybrid custody.
    let key=DataKey::swtpm_fixture_key(request.device,request.binding,1,
        Zeroizing::new(bytes32(&dir,"data-key"))).unwrap();
    let commitment=profile.commitment().unwrap();
    if create{fs::write(dir.join("profile-pin"),commitment).unwrap();}
    let authorized=bytes32(&dir,"profile-pin");
    let set=TransportSet::new(Socket{path:dir.join("tpm.sock"),fenced:false},
        profile.authorities.iter().map(|p|p.definition.clone()).collect()).unwrap();
    let mut clients=core::array::from_fn(|i|{
        let (channel,def)=set.take(&profile.authorities[i].definition).unwrap();
        Client::new(channel,def,Zeroizing::new(bytes32(&dir,&std::format!("auth-p{i}")))).unwrap()
    });
    let mut disk=Image::open(&dir.join("primary.img"),PAGES,create);
    if create{seed_primary_catalog(&profile,&mut disk,&mut clients,&key);}
    struct Mounted{create:bool}
    impl Consumer for Mounted{
        type Output=RootPin;
        fn consume<D:BlockDevice,A:RootAuthority>(&mut self,s:&mut Storage<'_,D>,root:&mut A,
            key:&DataKey,slots:u64)->Result<RootPin,Error>{
            let permissions=InodePermissions{uid:0,gid:0,mode:0o755};
            let identity=Identity{uid:0,gid:0,groups:&[]};
            {
                let mut view=encrypted_storage::read_view::ReadView::open(s,root,key,identity,1,slots)
                    .map_err(|_|Error::Authentication)?;
                let mut out=[0;14];
                assert_eq!(view.read("/persistent",0,&mut out).map_err(|_|Error::Authentication)?,14);
                assert_eq!(&out,b"before restart");
                if !self.create{
                    let mut out=[0;11];
                    assert_eq!(view.read("/second",0,&mut out).map_err(|_|Error::Authentication)?,11);
                    assert_eq!(&out,b"durable COW");
                }
            }
            if self.create{s.create_catalog_file(root,key,1,"second",permissions,2,b"durable COW",slots,0)?;}
            root.current()
        }
    }
    // A changed physical identity or placement cannot reach the callback.
    assert!(profile.with_mount(&mut disk,[0;32],authorized,&mut clients,&key,&mut Mounted{create:false}).is_err());
    let mut wrong=profile.clone();wrong.authorities.swap(1,2);
    assert!(wrong.with_mount(&mut disk,device,authorized,&mut clients,&key,&mut Mounted{create:false}).is_err());
    if create{
        disk.flush().unwrap();
        fs::copy(dir.join("primary.img"),dir.join("old-primary.img")).unwrap();
    }
    let pin=profile.with_mount(&mut disk,device,authorized,&mut clients,&key,&mut Mounted{create}).unwrap();
    let mut pin_bytes=[0;40];pin_bytes[..8].copy_from_slice(&pin.generation.to_le_bytes());
    pin_bytes[8..].copy_from_slice(&pin.digest);
    if create{fs::write(dir.join("catalog-pin"),pin_bytes).unwrap();}
    else{assert_eq!(fs::read(dir.join("catalog-pin")).unwrap(),pin_bytes.as_slice());}
    disk.flush().unwrap();
    if !create{
        struct Never;
        impl Consumer for Never{
            type Output=();
            fn consume<D:BlockDevice,A:RootAuthority>(&mut self,_:&mut Storage<'_,D>,_:&mut A,
                _:&DataKey,_:u64)->Result<(),Error>{
                panic!("rollback image must never reach mount consumer")
            }
        }
        let mut old=Image::open(&dir.join("old-primary.img"),PAGES,false);
        assert!(profile.with_mount(&mut old,device,authorized,&mut clients,&key,&mut Never).is_err());
    }
}


// Positive integration of real hybrid envelopes, all seventeen swtpm
// indices and the external custody medium. Only disposable fixture
// material lives in the private runner directory, never in the image.
#[test]
#[ignore="requires isolated swtpm restart fixture; use scripts/test-swtpm-pool.sh"]
fn swtpm_custody_media_genesis_resumes_and_recovers(){
    use crate::{Context,block::{DataKey,Layout},
        authority::Manifest,custody::{self,Root,Binding,BootstrapPin,RECORD_BYTES,
            publication::{Genesis,SignedEnvelope}},
        encrypted_storage::{GenesisRequest,pooled::{relocation::Config,
            primary_mount::{Profile,AuthorityPlacement,DOMAINS,
                provision::{self,Policy,AuthorizedConsumer,media::{self,Media,CustodyPlacement,
                    BootstrapSecrets,GenesisPlan}}}}}};
    use block_dev::BlockDevice;
    use soso_storage_pool::device::lease::DynamicGeometry;
    use ed25519_dalek::Signer as _;
    use ml_dsa::{Keypair,KeyExport,MlDsa65,Seed};
    let dir=PathBuf::from(env::var_os("SOSO_SWTPM_FIXTURE_DIR").unwrap());
    let phase=env::var("SOSO_SWTPM_FIXTURE_PHASE").unwrap();
    let create=match phase.as_str(){"write"=>true,"recover"=>false,_=>panic!("invalid fixture phase")};
    let identity=bytes32(&dir,"identity");
    // The QEMU tests also store their programs there, and say how much room.
    let blocks=match fs::read_to_string(dir.join("boot-blocks")){
        Ok(text)=>text.trim().parse::<u64>().unwrap(),Err(_)=>64};
    let pool=(4*blocks).max(512);
    let request=GenesisRequest{device:[2;16],binding:[3;32],key_epoch:1,
        layout:Layout::Pairs,physical_blocks:blocks};
    let profile=Profile{device:bytes32(&dir,"pool-device"),
        geometry:DynamicGeometry::new(pool+32,(16,pool),(0,2)).unwrap(),
        config:Config{source:[0;32],pool:[5;32],request,guarantee:blocks,floor:0},
        transaction:[6;32],authorities:core::array::from_fn(|i|AuthorityPlacement{
            definition:definition(0x01501260+i as u32,DOMAINS[i],identity),
            slot_start:2*i as u64,initial:initial(&dir,&std::format!("init-m{i}"))})};
    let selector=definition(0x01501267,Domain::PrimaryMountPolicy,identity);
    let ed=ed25519_dalek::SigningKey::from_bytes(&bytes32(&dir,"media-sign-ed"));
    let mut pq_seed=Seed::default();pq_seed.copy_from_slice(&bytes32(&dir,"media-sign-pq"));
    let pq=ml_dsa::SigningKey::<MlDsa65>::from_seed(&pq_seed);
    let sign=|message:&[u8]|{
        let sig:ml_dsa::Signature<MlDsa65>=signature::Signer::sign(&pq,message);
        let mut bytes=Vec::from(ed.sign(message).to_bytes());
        bytes.extend_from_slice(sig.encode().as_slice());bytes
    };
    let mut public=Vec::from(ed.verifying_key().to_bytes());
    public.extend_from_slice(pq.verifying_key().to_bytes().as_slice());
    let keys=[public];
    let trusted=provision::keyring_commitment(&keys).unwrap();
    let mut material=Vec::new();let mut pins=Vec::new();
    for i in 0..9{
        let purpose=if i==7{Purpose::DataKey}else{Purpose::TpmNvAuth};
        let binding=if i<7{profile.authorities[i].definition.binding().unwrap()}
            else if i==7{request.binding}else{selector.binding().unwrap()};
        let seed:Zeroizing<[u8;crate::SEED_BYTES]>=Zeroizing::new(fs::read(
            dir.join(std::format!("media-seed-{i}"))).unwrap().try_into().unwrap());
        let root=Root::import(Zeroizing::new(bytes32(&dir,&std::format!("media-root-{i}")))).unwrap();
        let public=crate::public_key(&seed).unwrap();
        let context=Context{device:request.device,recipient:digest(&public),revision:1,purpose};
        let name=|suffix:&str|dir.join(std::format!("media-{i}-{suffix}"));
        let custody_binding=Binding{context,provisioning:binding,root_epoch:1};
        if create{
            let secret=Zeroizing::new(if i==7{bytes32(&dir,"media-data-key")}else{
                bytes32(&dir,&std::format!("auth-m{}",if i==8{7}else{i}))});
            let envelope=crate::seal(&public,context,&secret).unwrap();
            let manifest=Manifest::for_envelope(context,binding,&envelope).unwrap().encode().unwrap();
            let signature=sign(&soso_firma::secret_manifest_message(&manifest).unwrap());
            let record=custody::seal_seed(&root,custody_binding,&seed).unwrap();
            fs::write(name("envelope"),envelope).unwrap();
            fs::write(name("manifest"),manifest).unwrap();
            fs::write(name("signature"),signature).unwrap();
            fs::write(name("wrapped"),record).unwrap();
        }
        let manifest=fs::read(name("manifest")).unwrap();
        let signature=fs::read(name("signature")).unwrap();
        let envelope=fs::read(name("envelope")).unwrap();
        let record:[u8;RECORD_BYTES]=fs::read(name("wrapped")).unwrap().try_into().unwrap();
        pins.push(BootstrapPin{binding:custody_binding,manifest_digest:digest(&manifest),
            custody_digest:digest(&record)});
        material.push((manifest,signature,envelope,record));
    }
    let bundles=core::array::from_fn(|i|SignedEnvelope{manifest:&material[i].0,
        signature:&material[i].1,envelope:&material[i].2,keys:&keys});
    let bootstrap=SignedEnvelope{manifest:&material[8].0,signature:&material[8].1,
        envelope:&material[8].2,keys:&keys};
    let media=Media{device:bytes32(&dir,"custody-device"),blocks:96,policy_slot:1,selector,
        custody:core::array::from_fn(|i|CustodyPlacement{
            definition:definition(0x01501268+i as u32,Domain::Custody,identity),
            provider_slot:3+2*i as u64,seed_slot:23+2*i as u64,
            initial:initial(&dir,&std::format!("init-m{}",8+i)),
            genesis_pin_digest:digest(&pins[i].encode().unwrap())})};
    let candidate=media.commitment(&profile,&keys,&bundles,&bootstrap).unwrap();
    let policy=Policy::prepare(&profile,&media.selector,
        &core::array::from_fn(|i|media.custody[i].definition.clone()),&keys,&bundles).unwrap();
    let initial=initial(&dir,"init-m7");
    if create{
        fs::write(dir.join("media-pin"),candidate).unwrap();
        fs::write(dir.join("media-genesis-pin"),media::genesis_commitment(candidate,initial).unwrap()).unwrap();
        fs::write(dir.join("media-policy-signature"),
            sign(&soso_firma::primary_mount_policy_message(&policy.encode().unwrap()).unwrap())).unwrap();
    }
    let authorized=bytes32(&dir,"media-pin");
    let signature=fs::read(dir.join("media-policy-signature")).unwrap();
    let secrets=||core::array::from_fn(|i|BootstrapSecrets{
        auth:Zeroizing::new(bytes32(&dir,&std::format!("auth-m{}",8+i))),
        protector:Zeroizing::new(bytes32(&dir,&std::format!("media-protector-{i}")))});
    let genesis=||GenesisPlan{policy_initial:initial,authorized:bytes32(&dir,"media-genesis-pin"),
        custodians:core::array::from_fn(|i|Genesis{
            root:Root::import(Zeroizing::new(bytes32(&dir,&std::format!("media-root-{i}")))).unwrap(),
            pin:pins[i],record:material[i].3})};
    let socket=||Socket{path:dir.join("tpm.sock"),fenced:false};
    #[derive(Clone,Copy)]
    enum PayloadStep{Map,Prepare,Reserve,Placement,Select,PreviewMigration,Migrate,Retain}
    struct Payload<'a>{dir:&'a Path,step:PayloadStep}
    impl<T:Transport> AuthorizedConsumer<T> for Payload<'_>{
        type Output=();
        fn consume(&mut self,p:&Profile,pin:[u8;32],clients:&mut [Client<Channel<'_,T>>;7],
            key:&DataKey)->Result<(),Error>{
            use crate::encrypted_storage::{CatalogGenesisPlan,
                pooled::primary_mount::{DirectCatalogStep,DirectCatalogResult,DirectPlacement,
                    DirectMigration,DirectMigrationStep}};
            use sosofs::layout::InodePermissions;
            p.check(p.device,pin,clients)?;
            let mut disk=Image::open(&self.dir.join("media-primary.img"),p.geometry.device_blocks(),false);
            let permissions=InodePermissions{uid:0,gid:0,mode:0o755};
            let read=|name:&str|fs::read(self.dir.join(name)).map_err(|_|Error::Authentication);
            let load_plan=||CatalogGenesisPlan::decode(&read("direct-catalog-plan")?,
                bytes32(self.dir,"direct-catalog-pin"));
            let load_placement=||DirectPlacement::decode(p,&read("direct-placement")?,
                bytes32(self.dir,"direct-placement-pin"));
            let load_migration=||DirectMigration::decode(p,&read("direct-migration-plan")?,
                bytes32(self.dir,"direct-migration-pin"));
            match self.step{
                PayloadStep::Map=>p.initialize_empty_map(&mut disk,p.device,pin,
                    bytes32(self.dir,"direct-map-pin"),clients)?,
                PayloadStep::Prepare=>{
                    let prepared=p.prepare_direct_catalog(&mut disk,p.device,pin,clients,key,permissions)?;
                    persist(self.dir,"direct-catalog-plan",&prepared.plan.encode()?)?;
                    persist(self.dir,"direct-catalog-pin",&prepared.plan.commitment()?)?;
                    persist(self.dir,"direct-reservation-pin",&prepared.reservation)?;
                },
                PayloadStep::Reserve=>{
                    let mut plan=load_plan()?;
                    if !matches!(p.direct_catalog(&mut disk,p.device,pin,clients,key,&mut plan,
                        permissions,DirectCatalogStep::Reserve{authorized:bytes32(self.dir,"direct-reservation-pin")})?,
                        DirectCatalogResult::Reserved(_)){return Err(Error::Authentication);}
                },
                PayloadStep::Placement=>{
                    assert!(p.prepare_direct_catalog(&mut disk,p.device,pin,clients,key,permissions).is_err());
                    let mut plan=load_plan()?;
                    let DirectCatalogResult::Placement(placement)=p.direct_catalog(&mut disk,p.device,pin,
                        clients,key,&mut plan,permissions,DirectCatalogStep::RecoverReservation{
                            authorized:bytes32(self.dir,"direct-reservation-pin")})?
                        else{return Err(Error::Authentication);};
                    persist(self.dir,"direct-placement",&placement.encode(p)?)?;
                    persist(self.dir,"direct-placement-pin",&placement.commitment(p)?)?;
                },
                PayloadStep::Select|PayloadStep::PreviewMigration=>{
                    let mut plan=load_plan()?;let placement=load_placement()?;
                    let step=DirectCatalogStep::ResumePlacement{placement,
                        authorized:bytes32(self.dir,"direct-placement-pin")};
                    let DirectCatalogResult::Selected(root)=p.direct_catalog(&mut disk,p.device,pin,
                        clients,key,&mut plan,permissions,step)? else{return Err(Error::Authentication);};
                    if matches!(self.step,PayloadStep::PreviewMigration){
                        let migration=p.direct_primary_migration(&mut disk,p.device,pin,clients,key,
                            DirectMigrationStep::Preview{root})?;
                        persist(self.dir,"direct-migration-plan",&migration.encode(p)?)?;
                        persist(self.dir,"direct-migration-pin",&migration.commitment(p)?)?;
                        persist(self.dir,"direct-retention-pin",&migration.anchor.commitment()?)?;
                    }
                },
                PayloadStep::Migrate=>{
                    let plan=load_migration()?;
                    let step=DirectMigrationStep::Resume{plan,authorized:bytes32(self.dir,"direct-migration-pin")};
                    if p.direct_primary_migration(&mut disk,p.device,pin,clients,key,step)?!=plan{
                        return Err(Error::Authentication);
                    }
                },
                PayloadStep::Retain=>{
                    let migration=load_migration()?;
                    let retained=p.direct_initial_retention(&mut disk,p.device,pin,clients,key,migration,
                        bytes32(self.dir,"direct-migration-pin"),bytes32(self.dir,"direct-retention-pin"),8*BLOCK_SIZE)?;
                    if retained.anchor!=migration.anchor{return Err(Error::Authentication);}
                },
            }
            disk.flush().map_err(|_|Error::Authentication)?;
            Ok(())
        }
    }
    struct Check<'a>{dir:&'a Path,create:bool,calls:usize}
    impl AuthorizedConsumer<Socket> for Check<'_>{
        type Output=();
        fn consume(&mut self,p:&Profile,pin:[u8;32],clients:&mut [Client<Channel<'_,Socket>>;7],
            key:&DataKey)->Result<(),Error>{
            use crate::{block::{RootPin,journal::RootAuthority},
                encrypted_storage::{self,Storage,pooled::primary_mount::Consumer}};
            use sosofs::{layout::InodePermissions,permissions::Identity};
            p.check(p.device,pin,clients)?;
            struct Mounted{create:bool,tree:Option<PathBuf>}
            /// Everything below `from`, owned by root and in order of name.
            /// What only its owner can read on the host stays so.
            fn store<D:BlockDevice,A:RootAuthority>(s:&mut Storage<'_,D>,root:&mut A,key:&DataKey,
                slots:u64,parent:u64,from:&Path)->Result<(),Error>{
                let mut entries:Vec<_>=fs::read_dir(from).unwrap().map(|e|e.unwrap()).collect();
                entries.sort_by_key(|e|e.file_name());
                for entry in entries{
                    let name=entry.file_name().into_string().unwrap();
                    let private=std::os::unix::fs::PermissionsExt::mode(
                        &entry.metadata().unwrap().permissions())&0o077==0;
                    let directory=entry.file_type().unwrap().is_dir();
                    let permissions=InodePermissions{uid:0,gid:0,
                        mode:if private && !directory{0o600}else{0o755}};
                    if directory{
                        let ino=s.create_catalog_directory(root,key,parent,&name,permissions,3,slots,0)?.0;
                        store(s,root,key,slots,ino,&entry.path())?;
                    }else{
                        let content=fs::read(entry.path()).unwrap();
                        s.create_catalog_file(root,key,parent,&name,permissions,4,&content,slots,0)?;
                    }
                }
                Ok(())
            }
            impl Consumer for Mounted{
                type Output=RootPin;
                fn consume<D:BlockDevice,A:RootAuthority>(&mut self,s:&mut Storage<'_,D>,root:&mut A,
                    key:&DataKey,slots:u64)->Result<RootPin,Error>{
                    let identity=Identity{uid:0,gid:0,groups:&[]};
                    if self.create{
                        let permissions=InodePermissions{uid:0,gid:0,mode:0o640};
                        s.create_catalog_file(root,key,1,"persistent",permissions,1,b"before restart",slots,0)?;
                        s.create_catalog_file(root,key,1,"second",permissions,2,b"durable COW",slots,0)?;
                    }
                    // Only for the QEMU tests that boot from this catalog.
                    if let Some(tree)=self.tree.as_deref().filter(|_|self.create){
                        let other=InodePermissions{uid:1000,gid:1000,mode:0o600};
                        store(s,root,key,slots,1,tree)?;
                        s.create_catalog_file(root,key,1,"private",other,5,b"of another user",slots,0)?;
                    }
                    {
                        let mut view=encrypted_storage::read_view::ReadView::open(s,root,key,identity,1,slots)
                            .map_err(|_|Error::Authentication)?;
                        let mut out=[0;14];
                        assert_eq!(view.read("/persistent",0,&mut out).map_err(|_|Error::Authentication)?,14);
                        assert_eq!(&out,b"before restart");
                        let mut out=[0;11];
                        assert_eq!(view.read("/second",0,&mut out).map_err(|_|Error::Authentication)?,11);
                        assert_eq!(&out,b"durable COW");
                    }
                    root.current()
                }
            }
            let pages=p.geometry.device_blocks();
            let path=self.dir.join("media-primary.img");
            let mut disk=Image::open(&path,pages,false);
            let root=p.with_mount(&mut disk,p.device,pin,clients,key,&mut Mounted{create:self.create,
                tree:Some(self.dir.join("boot-tree")).filter(|p|p.exists())})?;
            let mut bytes=[0;40];bytes[..8].copy_from_slice(&root.generation.to_le_bytes());
            bytes[8..].copy_from_slice(&root.digest);
            let root_path=self.dir.join("media-primary-root-pin");
            if self.create{fs::write(root_path,bytes).unwrap();}
            else{assert_eq!(fs::read(root_path).unwrap(),bytes.as_slice());}
            disk.flush().unwrap();
            self.calls+=1;Ok(())
        }
    }
    struct Never;
    impl AuthorizedConsumer<Socket> for Never{
        type Output=();
        fn consume(&mut self,_:&Profile,_:[u8;32],_:&mut [Client<Channel<'_,Socket>>;7],_:&DataKey)
            ->Result<(),Error>{panic!("incomplete custody must not admit a consumer")}
    }
    let path=dir.join("custody.img");
    let mut disk=Image::open(&path,media.blocks,create);
    if create{
        for n in 0..media.blocks{
            if !media.ranges().iter().any(|&(s,len)|n>=s && n-s<len){
                disk.write_block(n,&[0xa5;BLOCK_SIZE]).unwrap();
            }
        }
        disk.flush().unwrap();
        // Bootstrap is always first. For each of the nine providers,
        // cut seed and checkpoint writes and their flushes. Then let
        // the actual TPM extend succeed and lose its response. The
        // next iteration reopens every lease and observes that selection.
        // No resetting or redefining any index between these failures.
        let mut selected=Vec::<(u64,block_dev::Block)>::new();
        for i in [8usize,0,1,2,3,4,5,6,7]{
            let placement=&media.custody[i];
            for target in [placement.seed_slot,placement.provider_slot]{
                for flush_cut in [false,true]{
                    {
                        let mut cut=Cut{disk:&mut disk,target,flush_cut,armed:false,hit:false};
                        assert!(media::provision_media(&media,&profile,&mut cut,media.device,authorized,socket(),
                            secrets(),&keys,trusted,&bundles,&bootstrap,&signature,genesis()).is_err());
                        assert!(cut.hit,"provider {i} target {target} flush {flush_cut}");
                    }
                    // Make the simulated persisted prefix deterministic.
                    // A failed flush may leave candidate bytes on disk;
                    // they still cannot authorize an NV selection.
                    disk.flush().unwrap();
                    for (n,expected) in &selected{
                        let mut actual=[0;BLOCK_SIZE];disk.read_block(*n,&mut actual).unwrap();
                        assert_eq!(&actual,expected);
                    }
                }
            }
            let hit=core::cell::Cell::new(false);
            let transport=LostExtend{inner:socket(),index:placement.definition.index,hit:&hit};
            assert!(media::provision_media(&media,&profile,&mut disk,media.device,authorized,transport,
                secrets(),&keys,trusted,&bundles,&bootstrap,&signature,genesis()).is_err());
            assert!(hit.get(),"provider {i} did not lose committed TPM response");
            for n in [placement.seed_slot,placement.provider_slot]{
                let mut actual=[0;BLOCK_SIZE];disk.read_block(n,&mut actual).unwrap();
                selected.push((n,actual));
            }
        }
        // All nine providers are selected but policy is still unused.
        // Save the old image before any policy write, then cover both
        // publication I/O failures and a lost successful NV response.
        disk.flush().unwrap();
        fs::copy(&path,dir.join("custody-before-policy.img")).unwrap();
        assert!(media::with_media(&media,&profile,&mut disk,media.device,authorized,socket(),
            secrets(),&keys,trusted,&bundles,&bootstrap,&signature,&mut Never).is_err());
        for flush_cut in [false,true]{
            let mut cut=Cut{disk:&mut disk,target:media.policy_slot,flush_cut,armed:false,hit:false};
            assert!(media::provision_media(&media,&profile,&mut cut,media.device,authorized,socket(),
                secrets(),&keys,trusted,&bundles,&bootstrap,&signature,genesis()).is_err());
            assert!(cut.hit);
        }
        disk.flush().unwrap();
        let hit=core::cell::Cell::new(false);
        let transport=LostExtend{inner:socket(),index:media.selector.index,hit:&hit};
        assert!(media::provision_media(&media,&profile,&mut disk,media.device,authorized,transport,
            secrets(),&keys,trusted,&bundles,&bootstrap,&signature,genesis()).is_err());
        assert!(hit.get(),"policy did not lose committed TPM response");
    }
    media::provision_media(&media,&profile,&mut disk,media.device,authorized,socket(),
        secrets(),&keys,trusted,&bundles,&bootstrap,&signature,genesis()).unwrap();
    disk.flush().unwrap();
    let image=fs::read(&path).unwrap();
    let before=fs::read(dir.join("custody-before-policy.img")).unwrap();
    for n in 0..media.blocks as usize{
        // The two extra custodians are provisioned after baseline tests
        // and survive the emulator restart; their eight pages are checked
        // separately below.
        if n!=media.policy_slot as usize && (create || !(43..51).contains(&n)){
            assert_eq!(&image[n*BLOCK_SIZE..(n+1)*BLOCK_SIZE],&before[n*BLOCK_SIZE..(n+1)*BLOCK_SIZE]);
        }
    }
    if create{
        // Each phase has a new file handle, custody recovery, transport
        // and set of seven NV clients. A successful real TPM extend
        // followed by a lost response must be resolved from selection.
        let payload_path=dir.join("media-primary.img");
        drop(Image::open(&payload_path,profile.geometry.device_blocks(),true));
        persist(&dir,"direct-map-pin",&profile.preview_empty_map().unwrap().1).unwrap();
        macro_rules! run_payload{
            ($step:expr)=>{
                media::with_media(&media,&profile,&mut disk,media.device,authorized,socket(),
                    secrets(),&keys,trusted,&bundles,&bootstrap,&signature,
                    &mut Payload{dir:&dir,step:$step}).unwrap()
            }
        }
        macro_rules! lose_payload{
            ($step:expr,$index:expr)=>{{
                let hit=core::cell::Cell::new(false);
                let transport=LostExtend{inner:socket(),index:profile.authorities[$index].definition.index,hit:&hit};
                assert!(media::with_media(&media,&profile,&mut disk,media.device,authorized,transport,
                    secrets(),&keys,trusted,&bundles,&bootstrap,&signature,
                    &mut Payload{dir:&dir,step:$step}).is_err());
                assert!(hit.get(),"payload NV response loss at index {}",$index);
            }}
        }
        lose_payload!(PayloadStep::Map,0);
        run_payload!(PayloadStep::Map);
        run_payload!(PayloadStep::Prepare);
        lose_payload!(PayloadStep::Reserve,0);
        run_payload!(PayloadStep::Placement);
        lose_payload!(PayloadStep::Select,1);
        lose_payload!(PayloadStep::Select,2);
        run_payload!(PayloadStep::Select);
        run_payload!(PayloadStep::PreviewMigration);
        lose_payload!(PayloadStep::Migrate,0);
        run_payload!(PayloadStep::Migrate);
        lose_payload!(PayloadStep::Retain,3);
        run_payload!(PayloadStep::Retain);
        let selected=fs::read(&payload_path).unwrap();
        run_payload!(PayloadStep::Retain);
        assert_eq!(fs::read(&payload_path).unwrap(),selected);
        fs::copy(&payload_path,dir.join("media-primary-before-write.img")).unwrap();
    }
    // Extend an already selected policy without touching the seven
    // mount selectors, policy or any baseline custody slot.
    use crate::encrypted_storage::pooled::primary_mount::ota::Placement;
    use media::ota::{self as extension_media,Extension,Recovery};
    let authority=AuthorityPlacement{definition:definition(0x01501271,Domain::OtaInventory,identity),
        slot_start:14,initial:self::initial(&dir,"init-m17")};
    let seed:Zeroizing<[u8;crate::SEED_BYTES]>=Zeroizing::new(fs::read(dir.join("media-seed-9")).unwrap().try_into().unwrap());
    let root=||Root::import(Zeroizing::new(bytes32(&dir,"media-root-9"))).unwrap();
    let public=crate::public_key(&seed).unwrap();
    let context=Context{device:request.device,recipient:digest(&public),revision:1,purpose:Purpose::TpmNvAuth};
    let binding=authority.definition.binding().unwrap();
    let custody_binding=Binding{context,provisioning:binding,root_epoch:1};
    if create{
        let secret=Zeroizing::new(bytes32(&dir,"auth-m17"));
        let envelope=crate::seal(&public,context,&secret).unwrap();
        let manifest=Manifest::for_envelope(context,binding,&envelope).unwrap().encode().unwrap();
        let signature=sign(&soso_firma::secret_manifest_message(&manifest).unwrap());
        let record=custody::seal_seed(&root(),custody_binding,&seed).unwrap();
        persist(&dir,"ota-custody-envelope",&envelope).unwrap();
        persist(&dir,"ota-custody-manifest",&manifest).unwrap();
        persist(&dir,"ota-custody-signature",&signature).unwrap();
        persist(&dir,"ota-custody-wrapped",&record).unwrap();
    }
    let raw=fs::read(dir.join("ota-custody-manifest")).unwrap();
    let sig=fs::read(dir.join("ota-custody-signature")).unwrap();
    let envelope=fs::read(dir.join("ota-custody-envelope")).unwrap();
    let record:[u8;RECORD_BYTES]=fs::read(dir.join("ota-custody-wrapped")).unwrap().try_into().unwrap();
    let pin=BootstrapPin{binding:custody_binding,manifest_digest:digest(&raw),custody_digest:digest(&record)};
    let bundle=SignedEnvelope{manifest:&raw,signature:&sig,envelope:&envelope,keys:&keys};
    let extension=Extension{inventory:Placement{authority},custody:CustodyPlacement{
        definition:definition(0x01501272,Domain::Custody,identity),
        provider_slot:43,seed_slot:45,initial:self::initial(&dir,"init-m18"),
        genesis_pin_digest:digest(&pin.encode().unwrap())}};
    if create{
        let candidate=extension.commitment(&media,&profile,authorized,&keys,&bundle).unwrap();
        persist(&dir,"ota-extension-pin",&candidate).unwrap();
        persist(&dir,"ota-extension-genesis-pin",&extension_media::genesis_commitment(candidate).unwrap()).unwrap();
    }
    let extra=||Recovery{extension:&extension,authorized:bytes32(&dir,"ota-extension-pin"),bundle:&bundle,
        secrets:BootstrapSecrets{auth:Zeroizing::new(bytes32(&dir,"auth-m18")),
            protector:Zeroizing::new(bytes32(&dir,"media-protector-9"))}};
    let plan=||extension_media::GenesisPlan{authorized:bytes32(&dir,"ota-extension-genesis-pin"),
        custodian:Genesis{root:root(),pin,record}};
    use crate::encrypted_storage::pooled::{primary_mount::ota::{Phase,ResultState},relocation::inventory::recovery::Action};
    struct InspectInventory{calls:usize}
    impl<T:Transport> AuthorizedConsumer<T> for InspectInventory{
        type Output=();
        fn consume(&mut self,_:&Profile,_:[u8;32],_:&mut [Client<Channel<'_,T>>;7],_:&DataKey)->Result<(),Error>{
            panic!("OTA extension fell back to ordinary consumer")
        }
        fn consume_with_inventory(&mut self,p:&Profile,authorized:[u8;32],
            clients:&mut [Client<Channel<'_,T>>;7],_:&DataKey,placement:&Placement,pin:[u8;32],
            inventory:&mut Client<Channel<'_,T>>)->Result<(),Error>{
            p.check(p.device,authorized,clients)?;
            placement.check(p,pin,inventory)?;
            use sosofs::shared_policy::journal::authority::nv_extend::NvDigest as WireNvDigest;
            if inventory.read_authenticated().map_err(|_|Error::Authentication)?==[0;32]{return Err(Error::Authentication);}
            self.calls+=1;Ok(())
        }
    }
    if create{
        disk.flush().unwrap();
        fs::copy(&path,dir.join("custody-before-ota.img")).unwrap();
        let mut invalid=plan();invalid.authorized=[0;32];
        let before=fs::read(&path).unwrap();
        assert!(extension_media::provision_ota_media(&media,&profile,&mut disk,media.device,authorized,socket(),
            secrets(),&keys,trusted,&bundles,&bootstrap,&signature,extra(),invalid).is_err());
        assert_eq!(fs::read(&path).unwrap(),before);
        // A different root with the approved pin/record cannot decrypt
        // the selected seed, and is not an alternate genesis.
        let mut invalid=plan();
        invalid.custodian.root=Root::import(Zeroizing::new(bytes32(&dir,"media-root-0"))).unwrap();
        assert!(extension_media::provision_ota_media(&media,&profile,&mut disk,media.device,authorized,socket(),
            secrets(),&keys,trusted,&bundles,&bootstrap,&signature,extra(),invalid).is_err());
        assert_eq!(fs::read(&path).unwrap(),before);
        let mut inspect=InspectInventory{calls:0};
        assert!(extension_media::with_ota_media(&media,&profile,&mut disk,media.device,authorized,socket(),
            secrets(),&keys,trusted,&bundles,&bootstrap,&signature,extra(),&mut inspect).is_err());
        assert_eq!(inspect.calls,0);
        // Before the base policy is selected the extension may not
        // initialize, even with its correct independent genesis plan.
        let mut old=Image::open(&dir.join("custody-before-policy.img"),media.blocks,false);
        let before=fs::read(dir.join("custody-before-policy.img")).unwrap();
        assert!(extension_media::provision_ota_media(&media,&profile,&mut old,media.device,authorized,socket(),
            secrets(),&keys,trusted,&bundles,&bootstrap,&signature,extra(),plan()).is_err());
        assert_eq!(fs::read(dir.join("custody-before-policy.img")).unwrap(),before);
        for target in [extension.custody.seed_slot,extension.custody.provider_slot]{
            for flush_cut in [false,true]{
                let mut cut=Cut{disk:&mut disk,target,flush_cut,armed:false,hit:false};
                assert!(extension_media::provision_ota_media(&media,&profile,&mut cut,media.device,authorized,socket(),
                    secrets(),&keys,trusted,&bundles,&bootstrap,&signature,extra(),plan()).is_err());
                assert!(cut.hit);
                disk.flush().unwrap();
            }
        }
        let hit=core::cell::Cell::new(false);
        let transport=LostExtend{inner:socket(),index:extension.custody.definition.index,hit:&hit};
        assert!(extension_media::provision_ota_media(&media,&profile,&mut disk,media.device,authorized,transport,
            secrets(),&keys,trusted,&bundles,&bootstrap,&signature,extra(),plan()).is_err());
        assert!(hit.get());
    }
    let selected=fs::read(&path).unwrap();
    let payload_before=fs::read(dir.join("media-primary.img")).unwrap();
    if create{
        extension_media::provision_ota_media(&media,&profile,&mut disk,media.device,authorized,socket(),
            secrets(),&keys,trusted,&bundles,&bootstrap,&signature,extra(),plan()).unwrap();
    }else{
        // Inventory has advanced; even the exact custody genesis must
        // not run again. Ordinary credential recovery remains valid.
        assert!(extension_media::provision_ota_media(&media,&profile,&mut disk,media.device,authorized,socket(),
            secrets(),&keys,trusted,&bundles,&bootstrap,&signature,extra(),plan()).is_err());
    }
    assert_eq!(fs::read(&path).unwrap(),selected);
    let mut inspect=InspectInventory{calls:0};
    extension_media::with_ota_media(&media,&profile,&mut disk,media.device,authorized,socket(),
        secrets(),&keys,trusted,&bundles,&bootstrap,&signature,extra(),&mut inspect).unwrap();
    assert_eq!(inspect.calls,1);
    assert_eq!(fs::read(&path).unwrap(),selected);
    assert_eq!(fs::read(dir.join("media-primary.img")).unwrap(),payload_before);
    let before=fs::read(dir.join("custody-before-ota.img")).unwrap();
    for n in 0..media.blocks as usize{
        // After the restart the selector custodian is there as well.
        if !(43..if create{47}else{51}).contains(&n){
            assert_eq!(&selected[n*BLOCK_SIZE..(n+1)*BLOCK_SIZE],&before[n*BLOCK_SIZE..(n+1)*BLOCK_SIZE]);
        }
    }
    // A replay of the custody disk before the extra selector was
    // published cannot recover the newer selected root.
    let mut old=Image::open(&dir.join("custody-before-ota.img"),media.blocks,false);
    let mut inspect=InspectInventory{calls:0};
    assert!(extension_media::with_ota_media(&media,&profile,&mut old,media.device,authorized,socket(),
        secrets(),&keys,trusted,&bundles,&bootstrap,&signature,extra(),&mut inspect).is_err());
    assert_eq!(inspect.calls,0);

    // Drive the real Primary inventory boundary using only the
    // recovered inventory credential. Payload I/O is on the isolated
    // fixture image, not the kernel NVMe adapter.
    struct InventoryPhase<'a>{dir:&'a Path,phase:Phase,old:bool}
    impl<T:Transport> AuthorizedConsumer<T> for InventoryPhase<'_>{
        type Output=ResultState;
        fn consume(&mut self,_:&Profile,_:[u8;32],_:&mut [Client<Channel<'_,T>>;7],_:&DataKey)
            ->Result<ResultState,Error>{Err(Error::Authentication)}
        fn consume_with_inventory(&mut self,p:&Profile,authorized:[u8;32],
            clients:&mut [Client<Channel<'_,T>>;7],key:&DataKey,placement:&Placement,pin:[u8;32],
            inventory:&mut Client<Channel<'_,T>>)->Result<ResultState,Error>{
            let path=self.dir.join(if self.old{"primary-before-inventory.img"}else{"media-primary.img"});
            let mut payload=Image::open(&path,p.geometry.device_blocks(),false);
            p.ota_inventory_phase(&mut payload,p.device,authorized,clients,key,
                placement,pin,inventory,self.phase)
        }
    }
    macro_rules! ota_phase{
        ($transport:expr,$phase:expr,$old:expr)=>{
            extension_media::with_ota_media(&media,&profile,&mut disk,media.device,authorized,$transport,
                secrets(),&keys,trusted,&bundles,&bootstrap,&signature,extra(),
                &mut InventoryPhase{dir:&dir,phase:$phase,old:$old})
        }
    }
    let payload_path=dir.join("media-primary.img");
    if create{
        // Baseline must still be the retained root, before ordinary
        // mounted writes. Persist the candidate independently.
        fs::copy(&payload_path,dir.join("primary-before-inventory.img")).unwrap();
        let ResultState::Genesis(candidate)=ota_phase!(socket(),Phase::PreviewGenesis,false).unwrap()
            else{panic!("expected inventory genesis");};
        persist(&dir,"ota-inventory-genesis",&candidate).unwrap();
        assert_eq!(fs::read(&payload_path).unwrap(),payload_before);
        assert!(ota_phase!(socket(),Phase::InspectRecovery,false).is_err());
        assert!(ota_phase!(socket(),Phase::Initialize{authorized:[0;32]},false).is_err());
        assert_eq!(fs::read(&payload_path).unwrap(),payload_before);
        let hit=core::cell::Cell::new(false);
        let transport=LostExtend{inner:socket(),index:extension.inventory.authority.definition.index,hit:&hit};
        assert!(ota_phase!(transport,Phase::Initialize{authorized:candidate},false).is_err());
        assert!(hit.get(),"inventory NV response not lost");
        let selected_payload=fs::read(&payload_path).unwrap();
        let ResultState::Status{root,history}=ota_phase!(socket(),Phase::Initialize{authorized:candidate},false).unwrap()
            else{panic!("expected selected genesis");};
        assert_eq!(history.revision(),1);assert!(history.entries().is_empty());
        assert_eq!(ota_phase!(socket(),Phase::PreviewGenesis,false).unwrap(),ResultState::Genesis(candidate));
        assert_eq!(fs::read(&payload_path).unwrap(),selected_payload);
        let ResultState::Recovery(status)=ota_phase!(socket(),Phase::InspectRecovery,false).unwrap()
            else{panic!("expected baseline recovery");};
        assert_eq!(status.root,root);assert_eq!(status.action,Action::VerifyBaseline);
        assert_eq!(fs::read(&payload_path).unwrap(),selected_payload);
        // Save the post-inventory, pre-root-write image for the old
        // root rollback test; the separate pre-inventory image is kept.
        fs::copy(&payload_path,dir.join("media-primary-before-write.img")).unwrap();
    }else{
        let selected_payload=fs::read(&payload_path).unwrap();
        let ResultState::Recovery(status)=ota_phase!(socket(),Phase::InspectRecovery,false).unwrap()
            else{panic!("expected selected inventory after restart");};
        assert_eq!(status.revision,1);assert_eq!(status.action,Action::VerifyBaseline);
        assert!(ota_phase!(socket(),Phase::Initialize{
            authorized:bytes32(&dir,"ota-inventory-genesis")},false).is_err());
        assert_eq!(fs::read(&payload_path).unwrap(),selected_payload);
    }
    let old_payload=fs::read(dir.join("primary-before-inventory.img")).unwrap();
    assert!(ota_phase!(socket(),Phase::InspectRecovery,true).is_err());
    assert_eq!(fs::read(dir.join("primary-before-inventory.img")).unwrap(),old_payload);
    assert_eq!(fs::read(&path).unwrap(),selected);

    let mut check=Check{dir:&dir,create,calls:0};
    media::with_media(&media,&profile,&mut disk,media.device,authorized,socket(),
        secrets(),&keys,trusted,&bundles,&bootstrap,&signature,&mut check).unwrap();
    assert_eq!(check.calls,1);
    // Exact genesis replay after successful selection is a read-only
    // confirmation. A prior image cannot use the newer TPM selection.
    media::provision_media(&media,&profile,&mut disk,media.device,authorized,socket(),
        secrets(),&keys,trusted,&bundles,&bootstrap,&signature,genesis()).unwrap();
    disk.flush().unwrap();
    assert_eq!(fs::read(&path).unwrap(),selected);
    // Roll back only the payload namespace, leaving custody and TPM
    // current. Keep this failure in a fresh transport session.
    struct Rollback<'a>{dir:&'a Path}
    impl AuthorizedConsumer<Socket> for Rollback<'_>{
        type Output=();
        fn consume(&mut self,p:&Profile,pin:[u8;32],clients:&mut [Client<Channel<'_,Socket>>;7],
            key:&DataKey)->Result<(),Error>{
            use crate::{block::journal::RootAuthority,
                encrypted_storage::{Storage,pooled::primary_mount::Consumer}};
            struct NeverMount;
            impl Consumer for NeverMount{
                type Output=();
                fn consume<D:BlockDevice,A:RootAuthority>(&mut self,_:&mut Storage<'_,D>,_:&mut A,
                    _:&DataKey,_:u64)->Result<(),Error>{panic!("rollback payload reached mount consumer")}
            }
            let mut old=Image::open(&self.dir.join("media-primary-before-write.img"),
                p.geometry.device_blocks(),false);
            p.with_mount(&mut old,p.device,pin,clients,key,&mut NeverMount)
        }
    }
    assert!(media::with_media(&media,&profile,&mut disk,media.device,authorized,socket(),
        secrets(),&keys,trusted,&bundles,&bootstrap,&signature,&mut Rollback{dir:&dir}).is_err());
    let mut old=Image::open(&dir.join("custody-before-policy.img"),media.blocks,false);
    assert!(media::with_media(&media,&profile,&mut old,media.device,authorized,socket(),
        secrets(),&keys,trusted,&bundles,&bootstrap,&signature,&mut Never).is_err());

    // Finally the eleventh custodian, over everything selected above.
    selector_custody::run(&selector_custody::Base{dir:&dir,identity,media:&media,profile:&profile,
        authorized,keys:&keys,trusted,bundles:&bundles,bootstrap:&bootstrap,signature:&signature,
        inventory:&extension,sign:&sign,secrets:&secrets,extra:&extra},&mut disk,&path,create);
}
mod ota_selector;
mod selector_custody;
mod boot_keyring;
mod boot_root;
