//! QEMU-only RAM fixture for the encrypted catalog and scoped VFS view.
//! Never accesses a physical disk or real TPM. No production trust or
//! mounting is provided by this feature; no test authority escapes it.
use block_dev::MemBlockDevice;
use soso_secrets::{Error,block::{DataKey,Layout,RootCommitment,RootPin,journal::RootAuthority},
    encrypted_storage::{GenesisAuthority,GenesisRequest,Storage,provision_empty_catalog,
        read_view::{ReadView,ViewError}}};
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
pub fn run()->!{
    if !qemu::bajo_hypervisor(){qemu::exit(ExitCode::Failed);}
    fixture(Layout::Pairs);
    crate::println!("V12_ENCRYPTED_RAM_PAIRS_OK");
    fixture(Layout::Packed);
    crate::println!("V12_ENCRYPTED_RAM_PACKED_OK");
    qemu::exit(ExitCode::Success)
}
