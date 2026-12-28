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
    // Boot fixture runs before scheduler initialization; its owners
    // are synthetic. The real dispatch adapter obtains them from PROCS.
    use soso_secrets::encrypted_storage::read_view::namespace::handles::{
        Table,TaskOwner,Kind,HandleError};
    let owner=TaskOwner{pid:42,space:99};
    let wrong=TaskOwner{pid:43,..owner};
    let mut table=Table::new(ns,owner,4).expect("descriptor table");
    table.validate_identity(owner,id).expect("credentials");
    let dir=table.open(owner,"/data",Kind::Directory).expect("directory descriptor");
    let file=table.open_at(owner,dir,"file",Kind::File).expect("relative file");
    assert_eq!(table.read(wrong,file,&mut out),Err(HandleError::Owner));
    assert_eq!(out,[0;16]);
    assert_eq!(table.read(owner,file,&mut out[..3]).expect("first read"),3);
    assert_eq!(&out[..3],b"mou");
    assert_eq!(table.pread(owner,file,6,&mut out[..1]).expect("pread"),1);
    assert_eq!(out[0],b'd');
    assert_eq!(table.read(owner,file,&mut out).expect("next read"),4);
    assert_eq!(&out[..4],b"nted");
    assert_eq!(table.read_dir(owner,dir).expect("readdir").as_deref(),Some("file"));
    assert_eq!(table.read_dir(owner,dir).expect("directory EOF"),None);
    table.close(owner,file).expect("close");
    assert_eq!(table.read(owner,file,&mut out),Err(HandleError::InvalidHandle));
    assert_eq!(out,[0;16]);
    table.revoke();
    assert_eq!(table.read_dir(owner,dir),Err(HandleError::Revoked));
    crate::println!("V12_ENCRYPTED_RAM_HANDLES_OK");
}
fn writable_upper_fixture(){
    let upper_req=GenesisRequest{device:[8;16],binding:[9;32],key_epoch:1,
        layout:Layout::Pairs,physical_blocks:98};
    let lower_req=GenesisRequest{device:[10;16],binding:[11;32],key_epoch:1,
        layout:Layout::Packed,physical_blocks:122};
    let mut upper=MemBlockDevice::new(upper_req.physical_blocks);
    let mut lower=MemBlockDevice::new(lower_req.physical_blocks);
    let mut ua=RamAuthority{request:upper_req,current:None};
    let mut la=RamAuthority{request:lower_req,current:None};
    let uk=DataKey::generate(upper_req.device,upper_req.binding,1).expect("upper key");
    let lk=DataKey::generate(lower_req.device,lower_req.binding,1).expect("lower key");
    let dir=InodePermissions{uid:1000,gid:100,mode:0o750};
    let file=InodePermissions{mode:0o640,..dir};
    provision_empty_catalog(&mut upper,&mut ua,&uk,upper_req,128,dir).expect("upper");
    provision_empty_catalog(&mut lower,&mut la,&lk,lower_req,128,dir).expect("lower");
    {
        let mut s=Storage::attach_current(&mut lower,&mut la).expect("lower attach");
        s.create_catalog_file(&mut la,&lk,1,"original",file,1,b"lower",128,0)
            .expect("lower file");
    }
    let tree={
        let mut s=Storage::attach_current(&mut lower,&mut la).expect("lower attach");
        s.create_catalog_directory(&mut la,&lk,1,"tree",dir,1,128,0).expect("tree").0
    };
    {
        let mut s=Storage::attach_current(&mut lower,&mut la).expect("lower attach");
        s.create_catalog_file(&mut la,&lk,tree,"file",file,1,b"child",128,0).expect("child");
    }
    let lower_pin=la.current().expect("lower pin");
    {
        let mut ls=Storage::attach_current(&mut lower,&mut la).expect("lower attach");
        let id=Identity{uid:1000,gid:100,groups:&[]};
        let mut lv=ReadView::open(&mut ls,&mut la,&lk,id,1,128).expect("lower view");
        {
            let mut s=Storage::attach_current(&mut upper,&mut ua).expect("upper attach");
            s.overlay_copy_up(&mut ua,&uk,&mut lv,id,1,"/original",Some("/renamed"),
                Some(b"upper"),2,128,0).expect("copy-up and rename");
        }
        {
            let mut s=Storage::attach_current(&mut upper,&mut ua).expect("upper attach");
            s.overlay_write_at(&mut ua,&uk,&mut lv,id,1,"/renamed",4098,b"Z",3,128,0)
                .expect("sparse write");
        }
        {
            let mut s=Storage::attach_current(&mut upper,&mut ua).expect("upper attach");
            let mut uv=ReadView::open(&mut s,&mut ua,&uk,id,1,128).expect("upper view");
            let mut out=[9u8;4];
            assert_eq!(uv.read("/renamed",4096,&mut out).expect("sparse tail"),3);
            assert_eq!(out,[0,0,b'Z',0]);
        }
        {
            let mut s=Storage::attach_current(&mut upper,&mut ua).expect("upper attach");
            s.overlay_truncate_upper(&mut ua,&uk,&mut lv,id,1,"/renamed",5,4,128,0)
                .expect("truncate");
        }
        {
            let mut s=Storage::attach_current(&mut upper,&mut ua).expect("upper attach");
            s.overlay_truncate_upper(&mut ua,&uk,&mut lv,id,1,"/renamed",8192,5,128,0)
                .expect("extend sparse");
        }
        {
            let mut s=Storage::attach_current(&mut upper,&mut ua).expect("upper attach");
            s.overlay_rename_directory(&mut ua,&uk,&mut lv,id,1,"/tree","/moved",6,128,0)
                .expect("rename lower tree");
        }
        {
            let mut s=Storage::attach_current(&mut upper,&mut ua).expect("upper attach");
            s.overlay_mkdir(&mut ua,&uk,&mut lv,id,1,"/tree",0o750,0,7,128,0)
                .expect("opaque recreation");
        }
        let mut s=Storage::attach_current(&mut upper,&mut ua).expect("upper reattach");
        let mut uv=ReadView::open(&mut s,&mut ua,&uk,id,1,128).expect("upper view");
        let mut out=[0u8;5];
        assert_eq!(uv.read("/renamed",0,&mut out).expect("upper read"),5);
        assert_eq!(&out,b"upper");
        assert_eq!(uv.read("/renamed",4096,&mut out).expect("truncated extent"),5);
        assert_eq!(out,[0;5]);
        assert_eq!(uv.stat("/original"),Err(ViewError::Whiteout));
        assert_eq!(lv.read("/original",0,&mut out).expect("lower read"),5);
        assert_eq!(&out,b"lower");
        assert_eq!(uv.read("/moved/file",0,&mut out).expect("renamed tree child"),5);
        assert_eq!(&out,b"child");
        assert!(uv.list("/tree",0).expect("empty recreated tree").is_empty());
        assert_eq!(uv.stat("/tree/file"),Err(ViewError::NotFound));
        assert_eq!(lv.read("/tree/file",0,&mut out).expect("unchanged lower child"),5);
        assert_eq!(&out,b"child");
    }
    assert_eq!(la.current().expect("lower pin"),lower_pin);
}
fn streaming_tree_fixture(){
    let upper_req=GenesisRequest{device:[12;16],binding:[13;32],key_epoch:1,
        layout:Layout::Pairs,physical_blocks:402};
    let lower_req=GenesisRequest{device:[14;16],binding:[15;32],key_epoch:1,
        layout:Layout::Packed,physical_blocks:422};
    let mut upper=MemBlockDevice::new(upper_req.physical_blocks);
    let mut lower=MemBlockDevice::new(lower_req.physical_blocks);
    let mut ua=RamAuthority{request:upper_req,current:None};
    let mut la=RamAuthority{request:lower_req,current:None};
    let uk=DataKey::generate(upper_req.device,upper_req.binding,1).expect("upper key");
    let lk=DataKey::generate(lower_req.device,lower_req.binding,1).expect("lower key");
    let p=InodePermissions{uid:1000,gid:100,mode:0o750};
    provision_empty_catalog(&mut upper,&mut ua,&uk,upper_req,512,p).expect("upper");
    provision_empty_catalog(&mut lower,&mut la,&lk,lower_req,512,p).expect("lower");
    let tree={
        let mut s=Storage::attach_current(&mut lower,&mut la).expect("lower attach");
        s.create_catalog_directory(&mut la,&lk,1,"tree",p,1,512,0).expect("tree").0
    };
    {
        let mut s=Storage::attach_current(&mut lower,&mut la).expect("lower attach");
        // Test input only. The copy path itself does not allocate this
        // full plaintext buffer: it streams the verified records.
        let bytes=alloc::vec![0x3bu8;70*4096+11];
        s.create_catalog_file(&mut la,&lk,tree,"large",p,1,&bytes,512,0).expect("large file");
    }
    let old=ua.current().expect("old upper pin");
    let lower_pin=la.current().expect("lower pin");
    {
        let mut ls=Storage::attach_current(&mut lower,&mut la).expect("lower attach");
        let id=Identity{uid:1000,gid:100,groups:&[]};
        let mut lv=ReadView::open(&mut ls,&mut la,&lk,id,1,512).expect("lower view");
        {
            let mut s=Storage::attach_current(&mut upper,&mut ua).expect("upper attach");
            let pin=s.overlay_rename_directory(&mut ua,&uk,&mut lv,id,1,"/tree","/moved",
                2,512,0).expect("stream lower tree");
            assert_eq!(pin.generation,old.generation+1);
        }
        let mut s=Storage::attach_current(&mut upper,&mut ua).expect("upper reattach");
        let mut uv=ReadView::open(&mut s,&mut ua,&uk,id,1,512).expect("upper view");
        assert_eq!(uv.stat("/moved/large").expect("large stat").size,70*4096+11);
        assert_eq!(uv.stat("/tree"),Err(ViewError::Whiteout));
        let mut out=[9u8;16];
        assert_eq!(uv.read("/moved/large",70*4096,&mut out).expect("tail"),11);
        assert_eq!(&out[..11],&[0x3b;11]);
        assert_eq!(&out[11..],&[0;5]);
        assert_eq!(lv.read("/tree/large",64*4096,&mut out).expect("lower read"),16);
        assert_eq!(out,[0x3b;16]);
    }
    assert_eq!(la.current().expect("lower pin"),lower_pin);
}
pub fn run()->!{
    if !qemu::bajo_hypervisor(){qemu::exit(ExitCode::Failed);}
    fixture(Layout::Pairs);
    crate::println!("V12_ENCRYPTED_RAM_PAIRS_OK");
    fixture(Layout::Packed);
    crate::println!("V12_ENCRYPTED_RAM_PACKED_OK");
    multi_volume_fixture();
    crate::println!("V12_ENCRYPTED_RAM_MULTI_VOLUME_OK");
    writable_upper_fixture();
    crate::println!("V12_ENCRYPTED_RAM_COPY_UP_OK");
    crate::println!("V12_ENCRYPTED_RAM_SPARSE_WRITE_OK");
    crate::println!("V12_ENCRYPTED_RAM_OPAQUE_RENAME_OK");
    streaming_tree_fixture();
    crate::println!("V12_ENCRYPTED_RAM_STREAM_COPY_OK");
    qemu::exit(ExitCode::Success)
}
