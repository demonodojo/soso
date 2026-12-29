//! Guarded mount boundary on the real disposable NVMe command path.
//! No production admission. The fixture's NV values remain simulated;
//! custody-backed TPM clients can use the same bounded adapter without
//! exposing authValue or a raw data-key import in the kernel.
use super::{DynamicNvme,FixtureNv,PAGES,POOL_END,BLOCK_SIZE};
use block_dev::{BlockDevice,MemBlockDevice};
use soso_secrets::{digest,Error,
    block::{DataKey,Layout,RootPin,RootCommitment,journal::RootAuthority},
    encrypted_storage::{self,Storage,GenesisRequest,GenesisAuthority,Geometry,
        pooled::{primary_mount::{Profile,AuthorityPlacement,Consumer,DOMAINS},
            relocation::{Config,Relocation,retention::Retention}},
        read_view::{ReadView,ViewError}},
    nv_checkpoint::{self,BlockSlots,Journal,NvDigest},
    tpm_authority::Definition};
use soso_storage_pool::{Allocator,device::lease::{DeviceLease,DynamicGeometry},
    commit::authenticated::dynamic::{self,Dynamic,primary::Primary}};
use sosofs::{layout::InodePermissions,permissions::Identity};
use soso_hw::tpm::nv;

const START:u64=17;
const BLOCKS:u64=POOL_END-START;
const EXTRA:[(u64,u64);6]=[(3,2),(5,2),(7,2),(9,2),(11,2),(13,2)];

fn fixture_identity(bytes:usize)->[u8;32]{
    use sha2::{Digest,Sha256};
    let mut h=Sha256::new();
    h.update(b"soso disposable NVMe guarded fixture: soso-pool-test-only");
    h.update((bytes as u64).to_le_bytes());h.update(PAGES.to_le_bytes());
    h.finalize().into()
}

// Verify the entire caller-selected profile before entering the adapter.
// A valid digest alone cannot authorize guard pages or the source region.
// Keep the exclusive physical lease alive across all root/map NV work.
fn with_guarded_mount<N:NvDigest,C:Consumer>(
    lease:&super::super::nvme::PoolNamespaceLease,bytes:usize,profile:&Profile,
    authorized:[u8;32],clients:&mut [N;7],key:&DataKey,consumer:&mut C)
    ->Result<C::Output,Error>{
    let evidence=super::super::nvme::pool_test_evidence().ok_or(Error::Authentication)?;
    let [pool,_]=profile.geometry.ranges();
    let inside=|start:u64,len:u64|start>=1 &&
        start.checked_add(len).is_some_and(|end|end<=POOL_END);
    if !matches!(bytes,512|4096) || evidence.lba_bytes!=bytes as u64 ||
        evidence.namespace_lbas.checked_mul(evidence.lba_bytes)!=Some(PAGES*BLOCK_SIZE as u64) ||
        !evidence.permits_ordered_region(BLOCK_SIZE as u64,(POOL_END-1)*BLOCK_SIZE as u64) ||
        profile.geometry.device_blocks()!=PAGES || !inside(pool.0,pool.1) ||
        profile.authorities.iter().any(|p|!inside(p.slot_start,2)){
        return Err(Error::Authentication);
    }
    let identity=fixture_identity(bytes);
    profile.check(identity,authorized,clients)?;
    let mut device=DynamicNvme{lease,per_page:(BLOCK_SIZE/bytes) as u64};
    profile.with_mount(&mut device,identity,authorized,clients,key,consumer)
}

// Concrete bridge for a privileged, independently authenticated test
// provisioner. Client construction still requires selected hybrid
// custody envelopes; this function never initializes indices or keys.
// Deliberately unavailable on non-fixture namespaces and never called
// by normal boot. The provisioner owns the TPM and NVMe leases.
#[cfg(feature="tpm-storage-pool")]
#[allow(dead_code)]
pub(super) fn with_tpm_guarded_mount<C:Consumer>(
    lease:&super::super::nvme::PoolNamespaceLease,bytes:usize,profile:&Profile,
    authorized:[u8;32],
    clients:&mut [soso_secrets::tpm_authority::Client<
        soso_secrets::tpm_authority::Channel<'_,super::super::tpm::StorageTransport>>;7],
    key:&DataKey,consumer:&mut C)->Result<C::Output,Error>{
    with_guarded_mount(lease,bytes,profile,authorized,clients,key,consumer)
}

fn profile(bytes:usize)->Profile{
    let request=GenesisRequest{device:[0x21;16],binding:[0x22;32],key_epoch:1,
        layout:Layout::Pairs,physical_blocks:64};
    Profile{device:fixture_identity(bytes),
        geometry:DynamicGeometry::new(PAGES,(START,BLOCKS),(1,2)).expect("fixture geometry"),
        config:Config{source:[0x23;32],pool:[0x24;32],request,guarantee:64,floor:0},
        transaction:[0x25;32],authorities:core::array::from_fn(|i|{
            // These definitions are synthetic, NOT evidence of a TPM.
            let mut name=[i as u8+1;34];
            name[..2].copy_from_slice(&nv::SHA256.to_be_bytes());
            AuthorityPlacement{definition:Definition{device:request.device,tpm_identity:[0x26;32],
                domain:DOMAINS[i],index:0x01501240+i as u32,name,
                attributes:nv::AUTHREAD|nv::WRITTEN|(1<<2)|0x40,policy:alloc::vec::Vec::new()},
                slot_start:1+2*i as u64,initial:[0x30+i as u8;32]}
        })}
}

// Only the RAM scratch source has an explicit zero floor. The mounted
// catalog's floor is obtained from its authenticated pool allocation.
struct ScratchRoot<A>{inner:A,request:GenesisRequest}
impl<A:RootAuthority> RootAuthority for ScratchRoot<A>{
    fn current(&mut self)->Result<RootPin,Error>{self.inner.current()}
    fn compare_exchange(&mut self,old:RootPin,next:RootPin)->Result<(),Error>{
        self.inner.compare_exchange(old,next)
    }
    fn physical_floor(&mut self,r:RootCommitment,blocks:u64)->Result<u64,Error>{
        if r.device!=self.request.device || r.binding!=self.request.binding ||
            r.key_epoch!=self.request.key_epoch || r.layout!=self.request.layout ||
            blocks!=self.request.physical_blocks{return Err(Error::Authentication);}
        Ok(0)
    }
}
impl<A:GenesisAuthority> GenesisAuthority for ScratchRoot<A>{
    fn authorize_empty(&mut self,r:GenesisRequest)->Result<(),Error>{
        if r!=self.request{return Err(Error::Authentication);}
        self.inner.authorize_empty(r)
    }
    fn genesis_floor(&mut self,r:GenesisRequest)->Result<u64,Error>{
        if r!=self.request{return Err(Error::Authentication);}Ok(0)
    }
    fn initialize(&mut self,r:GenesisRequest,p:RootPin)->Result<(),Error>{
        if r!=self.request{return Err(Error::Authentication);}
        self.inner.initialize(r,p)
    }
}

fn seed(lease:&super::super::nvme::PoolNamespaceLease,bytes:usize,p:&Profile,
    clients:&mut [FixtureNv;7],key:&DataKey)->Result<(),Error>{
    let config=p.config;let request=config.request;
    let slots=Geometry::with_layout(request.physical_blocks,request.layout)?.slots();
    let permissions=InodePermissions{uid:1000,gid:100,mode:0o750};
    let file=InodePermissions{mode:0o640,..permissions};
    let mut device=DynamicNvme{lease,per_page:(BLOCK_SIZE/bytes) as u64};
    let mut physical=DeviceLease::new(&mut device,PAGES).map_err(|_|Error::Authentication)?;
    let (mut region,mut ms,regions)=physical.split_primary(p.geometry,&EXTRA)
        .map_err(|_|Error::Authentication)?;
    let [mut rs,mut ls,mut ts,_,_,_]=regions.try_into().map_err(|_|Error::InvalidContext)?;
    let [map_nv,root_nv,location_nv,retention_nv,_,_,_]=clients;
    let mut map_slots=BlockSlots::new(&mut ms)?;
    let mut root_slots=BlockSlots::new(&mut rs)?;
    let mut location_slots=BlockSlots::new(&mut ls)?;
    let mut retention_slots=BlockSlots::new(&mut ts)?;
    macro_rules! journal{
        ($nv:ident,$slots:ident,$i:expr)=>{
            Journal::new($nv,&mut $slots,DOMAINS[$i],p.authorities[$i].definition.binding()?)?
        }
    }
    let mut map=soso_secrets::nv_dynamic::Authority::new(journal!(map_nv,map_slots,0),p.device,
        config.pool,START,BLOCKS).map_err(|_|Error::Authentication)?;
    let allocator=Allocator::new(START,BLOCKS).map_err(|_|Error::InvalidContext)?;
    let first=dynamic::initial_pin(&map,p.device,config.pool,&allocator).map_err(|_|Error::Authentication)?;
    map.initialize_on_device(&mut region,p.authorities[0].initial,
        digest(&first.encode().map_err(|_|Error::Authentication)?),first,&allocator)
        .map_err(|_|Error::Authentication)?;
    let mut pool=Dynamic::open_leased(region,map,p.device,config.pool,PAGES,START,BLOCKS)
        .map_err(|_|Error::Authentication)?;
    let mut root=ScratchRoot{inner:soso_secrets::nv_root::Authority::new(journal!(root_nv,root_slots,1),
        soso_secrets::nv_root::Config{request,initial:p.authorities[1].initial})?,request};
    let mut raw=MemBlockDevice::new(request.physical_blocks);
    encrypted_storage::provision_empty_catalog(&mut raw,&mut root,key,request,slots,permissions)?;
    {
        let mut storage=Storage::attach_current(&mut raw,&mut root)?;
        storage.create_catalog_file(&mut root,key,1,"original",file,1,b"physical catalog",slots,0)?;
    }
    let pin=root.current()?;
    let mut relocation=Relocation::new(journal!(location_nv,location_slots,2),config)?;
    let prepared=Relocation::<FixtureNv,BlockSlots<'_,
        soso_storage_pool::device::lease::Region<'_,'_,DynamicNvme<'_>>>>::prepare_raw(config,pin)?;
    relocation.initialize_raw(p.authorities[2].initial,prepared,pin)?;
    relocation.migrate_batched(&mut pool,&mut raw,config.source,&mut root,key,8*BLOCK_SIZE)?;
    let mut retention=Retention::new(journal!(retention_nv,retention_slots,3),config,p.transaction)?;
    let anchor=relocation.ota_anchor(&mut pool,&mut root,key,p.transaction,pin)?;
    retention.capture(&mut relocation,&mut pool,&mut root,key,p.authorities[3].initial,
        anchor,anchor.commitment()?,8*BLOCK_SIZE)?;
    let next=pool.preview_primary_migration().map_err(|_|Error::Authentication)?;
    pool.migrate_primary(digest(&next.encode().map_err(|_|Error::Authentication)?))
        .map_err(|_|Error::Authentication)?;
    Ok(())
}

fn migrate_role(lease:&super::super::nvme::PoolNamespaceLease,bytes:usize,p:&Profile,
    clients:&mut [FixtureNv;7],key:&DataKey,finish:bool)->Result<(),Error>{
    let mut device=DynamicNvme{lease,per_page:(BLOCK_SIZE/bytes) as u64};
    let mut physical=DeviceLease::new(&mut device,PAGES).map_err(|_|Error::Authentication)?;
    let (region,mut ms,regions)=physical.split_primary(p.geometry,&EXTRA)
        .map_err(|_|Error::Authentication)?;
    let [mut rs,mut ls,mut ts,_,_,mut js]=regions.try_into().map_err(|_|Error::InvalidContext)?;
    let [map_nv,root_nv,location_nv,retention_nv,_,_,role_nv]=clients;
    let mut ms=BlockSlots::new(&mut ms)?;let mut rs=BlockSlots::new(&mut rs)?;
    let mut ls=BlockSlots::new(&mut ls)?;let mut ts=BlockSlots::new(&mut ts)?;
    let mut js=BlockSlots::new(&mut js)?;
    macro_rules! journal{
        ($nv:ident,$slots:ident,$i:expr)=>{
            Journal::new($nv,&mut $slots,DOMAINS[$i],p.authorities[$i].definition.binding()?)?
        }
    }
    let config=p.config;
    let map=soso_secrets::nv_dynamic::Authority::new(journal!(map_nv,ms,0),p.device,
        config.pool,START,BLOCKS).map_err(|_|Error::Authentication)?;
    let mut pool=Primary::open_leased(region,map,p.device,config.pool,PAGES,START,BLOCKS)
        .map_err(|_|Error::Authentication)?;
    let mut root=soso_secrets::nv_root::Authority::new(journal!(root_nv,rs,1),
        soso_secrets::nv_root::Config{request:config.request,initial:p.authorities[1].initial})?;
    let mut relocation=Relocation::new(journal!(location_nv,ls,2),config)?;
    let mut retention=Retention::new(journal!(retention_nv,ts,3),config,p.transaction)?;
    let mut role=journal!(role_nv,js,6);
    if finish{
        retention.finish_legacy_role(&mut relocation,&mut pool,&mut root,key,&mut role)?;
    }else{
        let plan=retention.preview_legacy_role(&mut relocation,&mut pool,&mut root,key,role.binding())?;
        retention.record_legacy_role(&mut relocation,&mut pool,&mut root,key,&mut role,
            p.authorities[6].initial,plan.commitment(config)?)?;
    }
    Ok(())
}

struct Mounted{write:bool}
impl Consumer for Mounted{
    type Output=RootPin;
    fn consume<D:BlockDevice,A:RootAuthority>(&mut self,s:&mut Storage<'_,D>,root:&mut A,
        key:&DataKey,slots:u64)->Result<RootPin,Error>{
        let identity=Identity{uid:1001,gid:200,groups:&[100]};
        {
            let mut view=ReadView::open(s,root,key,identity,1,slots).map_err(|_|Error::Authentication)?;
            let mut out=[0;32];
            if view.read("/original",0,&mut out).map_err(|_|Error::Authentication)?!=16 ||
                &out[..16]!=b"physical catalog"{return Err(Error::Authentication);}
            if !self.write && (view.read("/second",0,&mut out).map_err(|_|Error::Authentication)?!=11 ||
                &out[..11]!=b"durable COW"){return Err(Error::Authentication);}
        }
        {
            let identity=Identity{uid:2000,gid:200,groups:&[]};
            let mut view=ReadView::open(s,root,key,identity,1,slots).map_err(|_|Error::Authentication)?;
            let mut out=[0x55;32];
            if view.read("/original",0,&mut out)!=Err(ViewError::Denied) || out!=[0;32]{
                return Err(Error::Authentication);
            }
        }
        if self.write{
            let permissions=InodePermissions{uid:1000,gid:100,mode:0o640};
            s.create_catalog_file(root,key,1,"second",permissions,2,b"durable COW",slots,0)?;
        }
        root.current()
    }
}
struct Never;
impl Consumer for Never{
    type Output=();
    fn consume<D:BlockDevice,A:RootAuthority>(&mut self,_:&mut Storage<'_,D>,_:&mut A,
        _:&DataKey,_:u64)->Result<(),Error>{panic!("denied mount reached consumer")}
}

pub(super) fn probe(lease:&super::super::nvme::PoolNamespaceLease,bytes:usize)->Result<(),&'static str>{
    let p=profile(bytes);let authorized=p.commitment().map_err(|_|"guarded profile")?;
    let mut clients=core::array::from_fn(|i|FixtureNv{value:p.authorities[i].initial,domain:DOMAINS[i],
        binding:p.authorities[i].definition.binding().expect("fixture definition")});
    let r=p.config.request;
    let key=DataKey::generate(r.device,r.binding,r.key_epoch).map_err(|_|"guarded key")?;
    seed(lease,bytes,&p,&mut clients,&key).map_err(|_|"guarded seed")?;
    migrate_role(lease,bytes,&p,&mut clients,&key,false).map_err(|_|"guarded role intent")?;
    let before=clients.each_ref().map(|n|n.value);
    if with_guarded_mount(lease,bytes,&p,authorized,&mut clients,&key,&mut Never).is_ok() ||
        clients.each_ref().map(|n|n.value)!=before{return Err("guarded pending role admitted");}
    migrate_role(lease,bytes,&p,&mut clients,&key,true).map_err(|_|"guarded role finish")?;
    let before=clients.each_ref().map(|n|n.value);
    let mut wrong=p.clone();wrong.authorities[6].slot_start=POOL_END;
    if with_guarded_mount(lease,bytes,&wrong,authorized,&mut clients,&key,&mut Never).is_ok(){
        return Err("guarded source boundary");
    }
    clients.swap(4,5);
    if with_guarded_mount(lease,bytes,&p,authorized,&mut clients,&key,&mut Never).is_ok(){
        return Err("guarded substituted authority");
    }
    clients.swap(4,5);
    if clients.each_ref().map(|n|n.value)!=before{return Err("guarded rejection advanced NV");}
    let pin=with_guarded_mount(lease,bytes,&p,authorized,&mut clients,&key,&mut Mounted{write:true})
        .map_err(|_|"guarded write")?;
    let after=clients.each_ref().map(|n|n.value);
    if before[0]==after[0] || before[1]==after[1] || before[2..]!=after[2..]{
        return Err("guarded unexpected authority change");
    }
    if with_guarded_mount(lease,bytes,&p,authorized,&mut clients,&key,&mut Mounted{write:false})
        .map_err(|_|"guarded reopen")?!=pin || clients.each_ref().map(|n|n.value)!=after{
        return Err("guarded reopened state");
    }
    lease.flush()?;
    crate::println!("POOL_NVME_GUARDED_SIM_NV_OK sector={bytes}");
    Ok(())
}
