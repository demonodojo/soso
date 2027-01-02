//! Custody of the auxiliary selector credential, on the emulator. After
//! its one-time genesis the selector is opened only with the credential
//! recovered from the encrypted custody medium.
extern crate std;
use super::*;
use crate::{Context,Purpose,block::{DataKey,journal::RootAuthority},authority::Manifest,
    custody::{self,Root,Binding,BootstrapPin,RECORD_BYTES,publication::{Genesis,SignedEnvelope}},
    encrypted_storage::pooled::{
        primary_mount::{Profile,AuthorityPlacement,
            ota::{Placement,selector::{Selector,SessionConsumer}},
            provision::{AuthorizedConsumer,media::{Media,CustodyPlacement,BootstrapSecrets,
                ota::{self as lower,GenesisPlan,selector::{self as upper,Extension,Recovery,
                    with_selector_media,provision_selector_media}}}}},
        relocation::{Relocation,inventory::{Inventory,auxiliary::Auxiliary}}}};
use block_dev::BlockDevice;
use soso_storage_pool::commit::authenticated::classified::EncryptedPool;

pub(super) struct Base<'a>{
    pub dir:&'a Path,pub identity:[u8;32],
    pub media:&'a Media,pub profile:&'a Profile,pub authorized:[u8;32],
    pub keys:&'a [Vec<u8>],pub trusted:[u8;32],
    pub bundles:&'a [SignedEnvelope<'a>;8],pub bootstrap:&'a SignedEnvelope<'a>,
    pub signature:&'a [u8],pub inventory:&'a lower::Extension,
    pub sign:&'a dyn Fn(&[u8])->Vec<u8>,
    pub secrets:&'a dyn Fn()->[BootstrapSecrets;9],
    pub extra:&'a dyn Fn()->lower::Recovery<'a,'a>,
}
impl Base<'_>{
    fn socket(&self)->Socket{Socket{path:self.dir.join("tpm.sock"),fenced:false}}
    fn open<T:Transport,C:AuthorizedConsumer<T>>(&self,disk:&mut Image,transport:T,
        selector:Recovery<'_,'_>,consumer:&mut C)->Result<C::Output,Error>{
        with_selector_media(self.media,self.profile,disk,self.media.device,self.authorized,transport,
            (self.secrets)(),self.keys,self.trusted,self.bundles,self.bootstrap,self.signature,
            (self.extra)(),selector,consumer)
    }
    fn provision<D:BlockDevice,T:Transport>(&self,disk:&mut D,transport:T,
        selector:Recovery<'_,'_>,plan:GenesisPlan)->Result<(),Error>{
        provision_selector_media(self.media,self.profile,disk,self.media.device,self.authorized,transport,
            (self.secrets)(),self.keys,self.trusted,self.bundles,self.bootstrap,self.signature,
            (self.extra)(),selector,plan)
    }
}

#[derive(Clone,Copy)]
enum Step{Preview,Initialize([u8;32])}
impl SessionConsumer for Step{
    type Output=Option<[u8;32]>;
    fn consume<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,N:NvDigest,S:Slots,
        R:NvDigest,U:Slots>(&mut self,_:&mut Inventory<'_,N,S>,_:&mut Relocation<'_,M,T>,
        pool:&mut P,_:&mut A,selector:&mut Auxiliary<'_,R,U>,_:&DataKey)->Result<Self::Output,Error>{
        let unused=initial(&PathBuf::from(env::var_os("SOSO_SWTPM_FIXTURE_DIR").unwrap()),"init-m19");
        match *self{
            Step::Preview=>selector.preview_genesis(pool,unused).map(Some),
            Step::Initialize(approved)=>selector.initialize(pool,unused,approved).map(|()|None),
        }
    }
}
/// The whole path: recovered credentials, then the nine-index session.
struct Session<'a>{dir:&'a Path,step:Step,calls:usize}
impl<T:Transport> AuthorizedConsumer<T> for Session<'_>{
    type Output=Option<[u8;32]>;
    fn consume(&mut self,_:&Profile,_:[u8;32],_:&mut [Client<Channel<'_,T>>;7],_:&DataKey)
        ->Result<Self::Output,Error>{panic!("selector custody fell back to the mount consumer")}
    fn consume_with_inventory(&mut self,_:&Profile,_:[u8;32],_:&mut [Client<Channel<'_,T>>;7],
        _:&DataKey,_:&Placement,_:[u8;32],_:&mut Client<Channel<'_,T>>)
        ->Result<Self::Output,Error>{panic!("selector custody fell back to the inventory consumer")}
    fn consume_with_selector(&mut self,p:&Profile,authorized:[u8;32],
        clients:&mut [Client<Channel<'_,T>>;7],key:&DataKey,placement:&Placement,pin:[u8;32],
        inventory:&mut Client<Channel<'_,T>>,selector:&Selector,selector_pin:[u8;32],
        selector_nv:&mut Client<Channel<'_,T>>)->Result<Self::Output,Error>{
        self.calls+=1;
        let mut payload=Image::open(&self.dir.join("media-primary.img"),p.geometry.device_blocks(),false);
        p.with_ota_session(&mut payload,p.device,authorized,clients,key,placement,pin,inventory,
            selector,selector_pin,selector_nv,&mut self.step)
    }
}

pub(super) fn run(b:&Base<'_>,disk:&mut Image,path:&Path,create:bool){
    let dir=b.dir;
    let payload=dir.join("media-primary.img");
    let request=b.profile.config.request;
    let authority=AuthorityPlacement{definition:definition(0x01501273,Domain::OtaAuxiliary,b.identity),
        // Just after the pool, whatever its size.
        slot_start:b.profile.geometry.data_start()+b.profile.geometry.data_blocks(),initial:initial(dir,"init-m19")};
    let binding=authority.definition.binding().unwrap();
    let seed:Zeroizing<[u8;crate::SEED_BYTES]>=Zeroizing::new(
        fs::read(dir.join("media-seed-10")).unwrap().try_into().unwrap());
    let public=crate::public_key(&seed).unwrap();
    let context=Context{device:request.device,recipient:digest(&public),revision:1,
        purpose:Purpose::TpmNvAuth};
    let custody_binding=Binding{context,provisioning:binding,root_epoch:1};
    let root=|name:&str|Root::import(Zeroizing::new(bytes32(dir,name))).unwrap();
    if create{
        let secret=Zeroizing::new(bytes32(dir,"auth-m19"));
        let envelope=crate::seal(&public,context,&secret).unwrap();
        let manifest=Manifest::for_envelope(context,binding,&envelope).unwrap().encode().unwrap();
        let signature=(b.sign)(&soso_firma::secret_manifest_message(&manifest).unwrap());
        persist(dir,"selector-custody-envelope",&envelope).unwrap();
        persist(dir,"selector-custody-manifest",&manifest).unwrap();
        persist(dir,"selector-custody-signature",&signature).unwrap();
        persist(dir,"selector-custody-wrapped",
            &custody::seal_seed(&root("media-root-10"),custody_binding,&seed).unwrap()).unwrap();
    }
    let read=|name:&str|fs::read(dir.join(name)).unwrap();
    let (manifest,signature,envelope)=(read("selector-custody-manifest"),
        read("selector-custody-signature"),read("selector-custody-envelope"));
    let bundle=SignedEnvelope{manifest:&manifest,signature:&signature,envelope:&envelope,keys:b.keys};
    let record:[u8;RECORD_BYTES]=read("selector-custody-wrapped").try_into().unwrap();
    let pin_of=|record:&[u8;RECORD_BYTES]|BootstrapPin{binding:custody_binding,
        manifest_digest:digest(&manifest),custody_digest:digest(record)};
    let extension_of=|pin:&BootstrapPin|Extension{selector:Selector{authority:authority.clone()},
        custody:CustodyPlacement{definition:definition(0x01501274,Domain::Custody,b.identity),
            provider_slot:47,seed_slot:49,initial:initial(dir,"init-m20"),
            genesis_pin_digest:digest(&pin.encode().unwrap())}};
    let pin=pin_of(&record);
    let extension=extension_of(&pin);
    let commit=|e:&Extension|e.commitment(b.media,b.profile,b.inventory,
        bytes32(dir,"ota-extension-pin"),b.keys,&bundle).unwrap();
    if create{
        let candidate=commit(&extension);
        persist(dir,"selector-extension-pin",&candidate).unwrap();
        persist(dir,"selector-extension-genesis-pin",&upper::genesis_commitment(candidate).unwrap()).unwrap();
    }
    let secrets=||BootstrapSecrets{auth:Zeroizing::new(bytes32(dir,"auth-m20")),
        protector:Zeroizing::new(bytes32(dir,"media-protector-10"))};
    let recovery=||Recovery{extension:&extension,authorized:bytes32(dir,"selector-extension-pin"),
        bundle:&bundle,secrets:secrets()};
    let plan=||GenesisPlan{authorized:bytes32(dir,"selector-extension-genesis-pin"),
        custodian:Genesis{root:root("media-root-10"),pin,record}};
    let session=|step|Session{dir,step,calls:0};

    if create{
        disk.flush().unwrap();
        fs::copy(path,dir.join("custody-before-selector.img")).unwrap();
        let before=fs::read(path).unwrap();let payload_before=fs::read(&payload).unwrap();
        // Recovery does not initialize a custodian on its own.
        let mut early=session(Step::Preview);
        assert!(b.open(disk,b.socket(),recovery(),&mut early).is_err());assert_eq!(early.calls,0);
        // The approval of the inventory custodian is not valid here.
        let mut invalid=plan();invalid.authorized=lower::genesis_commitment(
            bytes32(dir,"selector-extension-pin")).unwrap();
        assert!(b.provision(disk,b.socket(),recovery(),invalid).is_err());
        let mut invalid=plan();invalid.custodian.root=root("media-root-0");
        assert!(b.provision(disk,b.socket(),recovery(),invalid).is_err());
        let mut reused=recovery();
        reused.secrets.protector=Zeroizing::new(bytes32(dir,"media-protector-9"));
        assert!(b.provision(disk,b.socket(),reused,plan()).is_err());
        // Fully approved, but sharing the symmetric root which already
        // protects the inventory custodian: only its live record tells.
        let shared=custody::seal_seed(&root("media-root-9"),custody_binding,&seed).unwrap();
        let shared_pin=pin_of(&shared);let shared_extension=extension_of(&shared_pin);
        let approved=commit(&shared_extension);
        assert!(b.provision(disk,b.socket(),Recovery{extension:&shared_extension,authorized:approved,
            bundle:&bundle,secrets:secrets()},GenesisPlan{
                authorized:upper::genesis_commitment(approved).unwrap(),
                custodian:Genesis{root:root("media-root-9"),pin:shared_pin,record:shared}}).is_err());
        assert!(fs::read(path).unwrap()==before);
        // Nor on a medium where the inventory custodian is missing.
        let old_path=dir.join("custody-before-ota.img");let old_bytes=fs::read(&old_path).unwrap();
        let mut old=Image::open(&old_path,b.media.blocks,false);
        assert!(b.provision(&mut old,b.socket(),recovery(),plan()).is_err());
        assert!(fs::read(&old_path).unwrap()==old_bytes);

        for target in [extension.custody.seed_slot,extension.custody.provider_slot]{
            for flush_cut in [false,true]{
                let mut cut=Cut{disk:&mut *disk,target,flush_cut,armed:false,hit:false};
                assert!(b.provision(&mut cut,b.socket(),recovery(),plan()).is_err());
                assert!(cut.hit);
                disk.flush().unwrap();
            }
        }
        let hit=core::cell::Cell::new(false);
        let transport=LostExtend{inner:b.socket(),index:extension.custody.definition.index,hit:&hit};
        assert!(b.provision(disk,transport,recovery(),plan()).is_err());assert!(hit.get());
        let selected=fs::read(path).unwrap();
        b.provision(disk,b.socket(),recovery(),plan()).unwrap();
        assert!(fs::read(path).unwrap()==selected);
        assert!(fs::read(&payload).unwrap()==payload_before);
        for n in 0..b.media.blocks as usize{
            if !(47..51).contains(&n){
                let at=n*BLOCK_SIZE..(n+1)*BLOCK_SIZE;
                assert!(selected[at.clone()]==before[at],"block {n} changed");
            }
        }

        // First use of the recovered credential: the selector genesis.
        let genesis=b.open(disk,b.socket(),recovery(),&mut session(Step::Preview)).unwrap().unwrap();
        assert!(fs::read(&payload).unwrap()==payload_before);
        persist(dir,"selector-custody-genesis",&genesis).unwrap();
        let hit=core::cell::Cell::new(false);
        let transport=LostExtend{inner:b.socket(),index:authority.definition.index,hit:&hit};
        assert!(b.open(disk,transport,recovery(),&mut session(Step::Initialize(genesis))).is_err());
        assert!(hit.get());
    }

    // Same checks right after the genesis and after the restart: it is
    // confirmed without a write, and the custodian is never created again.
    let custody_before=fs::read(path).unwrap();let payload_before=fs::read(&payload).unwrap();
    let approved=bytes32(dir,"selector-custody-genesis");
    let mut settled=session(Step::Initialize(approved));
    b.open(disk,b.socket(),recovery(),&mut settled).unwrap();assert_eq!(settled.calls,1);
    assert!(b.provision(disk,b.socket(),recovery(),plan()).is_err());
    let mut wrong=recovery();wrong.secrets.protector=Zeroizing::new([0x5a;32]);
    let mut refused=session(Step::Initialize(approved));
    assert!(b.open(disk,b.socket(),wrong,&mut refused).is_err());
    let old_path=dir.join("custody-before-selector.img");let old_bytes=fs::read(&old_path).unwrap();
    let mut old=Image::open(&old_path,b.media.blocks,false);
    assert!(b.open(&mut old,b.socket(),recovery(),&mut refused).is_err());
    assert_eq!(refused.calls,0);
    assert!(fs::read(&old_path).unwrap()==old_bytes);
    assert!(fs::read(path).unwrap()==custody_before);
    assert!(fs::read(&payload).unwrap()==payload_before);
    boot_root::run(b,&extension,&bundle,&secrets,path,create);
}
