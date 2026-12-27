//! QEMU-only RAM fixture for the encrypted catalog and scoped VFS view.
//! Never accesses a physical disk or real TPM. No production trust or
//! mounting is provided by this feature; no test authority escapes it.
use block_dev::MemBlockDevice;
use soso_secrets::{Error,block::{DataKey,Layout,RootCommitment,RootPin,journal::RootAuthority},
    encrypted_storage::{GenesisAuthority,GenesisRequest,Storage,provision_empty_catalog,
        read_view::{ReadView,ViewError,namespace::Namespace}}};
use sosofs::{layout::InodePermissions,permissions::Identity};
use crate::qemu::{self,ExitCode};

struct RamAuthority{request:GenesisRequest,current:Option<RootPin>}
impl RootAuthority for RamAuthority{
    fn current(&mut self)->Result<RootPin,Error>{self.current.ok_or(Error::Authentication)}
    fn compare_exchange(&mut self,old:RootPin,next:RootPin)->Result<(),Error>{
        if self.current!=Some(old) || old.generation.checked_add(1)!=Some(next.generation)
            || old.device!=next.device || old.binding!=next.binding || old.key_epoch!=next.key_epoch{
            return Err(Error::Authentication);
        }
        self.current=Some(next);Ok(())
    }
    fn physical_floor(&mut self,root:RootCommitment,blocks:u64)->Result<u64,Error>{
        if root.device!=self.request.device || root.binding!=self.request.binding
            || root.key_epoch!=self.request.key_epoch || root.layout!=self.request.layout
            || blocks!=self.request.physical_blocks{return Err(Error::Authentication);}
        Ok(0)
    }
}
impl GenesisAuthority for RamAuthority{
    fn authorize_empty(&mut self,request:GenesisRequest)->Result<(),Error>{
        if request!=self.request || self.current.is_some(){return Err(Error::Authentication);}
        Ok(())
    }
    fn genesis_floor(&mut self,request:GenesisRequest)->Result<u64,Error>{
        self.authorize_empty(request)?;Ok(0)
    }
    fn initialize(&mut self,request:GenesisRequest,pin:RootPin)->Result<(),Error>{
        self.authorize_empty(request)?;
        if pin.device!=request.device || pin.binding!=request.binding || pin.key_epoch!=request.key_epoch
            || pin.generation!=1{return Err(Error::Authentication);}
        self.current=Some(pin);Ok(())
    }
}
fn fixture(layout:Layout){
    let blocks=match layout{Layout::Pairs=>98,Layout::Packed=>122};
    let request=GenesisRequest{device:[2;16],binding:[3;32],key_epoch:1,layout,physical_blocks:blocks};
    let mut device=MemBlockDevice::new(blocks);
    let mut authority=RamAuthority{request,current:None};
    let key=DataKey::generate(request.device,request.binding,1).expect("fixture key");
    let owner=InodePermissions{uid:1000,gid:100,mode:0o750};
    let file=InodePermissions{mode:0o640,..owner};
    provision_empty_catalog(&mut device,&mut authority,&key,request,128,owner).expect("RAM genesis");
    let scope={
        let mut storage=Storage::attach_current(&mut device,&mut authority).expect("RAM attach");
        storage.create_catalog_directory(&mut authority,&key,1,"scope",owner,1,128,0)
            .expect("RAM directory").0
    };
    {
        let mut storage=Storage::attach_current(&mut device,&mut authority).expect("RAM attach");
        storage.create_catalog_file(&mut authority,&key,scope,"file",file,2,b"soso-encrypted",128,0)
            .expect("RAM file");
    }
    {
        let mut storage=Storage::attach_current(&mut device,&mut authority).expect("RAM attach");
        let identity=Identity{uid:1001,gid:200,groups:&[100]};
        let mut view=ReadView::open(&mut storage,&mut authority,&key,identity,scope,128)
            .expect("scoped view");
        let mut out=[0u8;32];
        assert_eq!(view.read("/file",0,&mut out).expect("authorized read"),14);
        assert_eq!(&out[..14],b"soso-encrypted");
        assert_eq!(view.list("/",1).expect("directory listing").len(),1);
        assert_eq!(view.read("/../file",0,&mut out),Err(ViewError::InvalidPath));
        assert_eq!(out,[0;32]);
    }
    {
        let mut storage=Storage::attach_current(&mut device,&mut authority).expect("RAM attach");
        let identity=Identity{uid:0,gid:0,groups:&[]};
        let mut view=ReadView::open(&mut storage,&mut authority,&key,identity,scope,128)
            .expect("unprivileged view");
        let mut out=[9u8;32];
        assert_eq!(view.read("/file",0,&mut out),Err(ViewError::Denied));
        assert_eq!(out,[0;32]);
    }
    let wrong=DataKey::generate(request.device,request.binding,1).expect("wrong key");
    let mut storage=Storage::attach_current(&mut device,&mut authority).expect("RAM attach");
    assert!(storage.verify_current(&wrong,128).is_err());
}
fn multi_volume_fixture(){
    let base_req=GenesisRequest{device:[4;16],binding:[5;32],key_epoch:1,
        layout:Layout::Pairs,physical_blocks:98};
    let data_req=GenesisRequest{device:[6;16],binding:[7;32],key_epoch:1,
        layout:Layout::Packed,physical_blocks:122};
    let mut base=MemBlockDevice::new(base_req.physical_blocks);
    let mut data=MemBlockDevice::new(data_req.physical_blocks);
    let mut base_auth=RamAuthority{request:base_req,current:None};
    let mut data_auth=RamAuthority{request:data_req,current:None};
    let base_key=DataKey::generate(base_req.device,base_req.binding,1).expect("base key");
    let data_key=DataKey::generate(data_req.device,data_req.binding,1).expect("data key");
    let dir=InodePermissions{uid:1000,gid:100,mode:0o750};
    let file=InodePermissions{mode:0o640,..dir};
    provision_empty_catalog(&mut base,&mut base_auth,&base_key,base_req,128,dir).expect("base");
    provision_empty_catalog(&mut data,&mut data_auth,&data_key,data_req,128,dir).expect("data");
    let mountpoint={
        let mut s=Storage::attach_current(&mut base,&mut base_auth).expect("base attach");
        s.create_catalog_directory(&mut base_auth,&base_key,1,"data",dir,1,128,0)
            .expect("mountpoint").0
    };
    {
        let mut s=Storage::attach_current(&mut base,&mut base_auth).expect("base attach");
        s.create_catalog_file(&mut base_auth,&base_key,mountpoint,"covered",file,1,b"hidden",128,0)
            .expect("covered data");
    }
    {
        let mut s=Storage::attach_current(&mut data,&mut data_auth).expect("data attach");
        s.create_catalog_file(&mut data_auth,&data_key,1,"file",file,1,b"mounted",128,0)
            .expect("mounted data");
    }
    let mut bs=Storage::attach_current(&mut base,&mut base_auth).expect("base attach");
    let mut ds=Storage::attach_current(&mut data,&mut data_auth).expect("data attach");
    let id=Identity{uid:1001,gid:200,groups:&[100]};
    let root=ReadView::open(&mut bs,&mut base_auth,&base_key,id,1,128).expect("root view");
    let mounted=ReadView::open(&mut ds,&mut data_auth,&data_key,id,1,128).expect("mounted view");
    let mut ns=Namespace::new(root).expect("namespace");
    ns.mount("/data",mounted).expect("independent volume mount");
    ns.seal().expect("seal namespace");
    let mut out=[0u8;16];
    assert_eq!(ns.read("/data/file",0,&mut out).expect("read mount"),7);
    assert_eq!(&out[..7],b"mounted");
    assert_eq!(ns.read("/data/covered",0,&mut out),Err(ViewError::NotFound));
    assert_eq!(out,[0;16]);
}
pub fn run()->!{
    if !qemu::bajo_hypervisor(){qemu::exit(ExitCode::Failed);}
    fixture(Layout::Pairs);
    crate::println!("V12_ENCRYPTED_RAM_PAIRS_OK");
    fixture(Layout::Packed);
    crate::println!("V12_ENCRYPTED_RAM_PACKED_OK");
    multi_volume_fixture();
    crate::println!("V12_ENCRYPTED_RAM_MULTI_VOLUME_OK");
    qemu::exit(ExitCode::Success)
}
