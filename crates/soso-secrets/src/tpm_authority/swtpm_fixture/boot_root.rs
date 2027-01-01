//! The complete boot path over the custody medium of the other fixture: area,
//! keyring, eleven custodians and the encrypted catalog, without writing.
//! With known PCR values in the directory it seals to them, for the QEMU test.
extern crate std;
use super::*;
use super::selector_custody::Base;
use crate::{block::{DataKey,journal::RootAuthority},custody::publication::SignedEnvelope,
    boot_keyring::{BootSecrets,Keyring,RecoveryKey,tpm::Pcrs},
    boot_root::{Area,Bundle,Descriptor,AREA_BLOCKS},
    encrypted_storage::{Storage,read_view::ReadView,pooled::primary_mount::{Consumer,
        provision::media::{BootstrapSecrets,ota::selector::Extension}}}};
use block_dev::{Block,BlockDevice,BlockError};
use sosofs::permissions::Identity;

/// Opening for boot must not need a write nor a flush.
struct ReadOnly(Image);
impl BlockDevice for ReadOnly{
    fn block_count(&self)->u64{self.0.block_count()}
    fn read_block(&mut self,n:u64,out:&mut Block)->Result<(),BlockError>{self.0.read_block(n,out)}
    fn write_block(&mut self,_:u64,_:&Block)->Result<(),BlockError>{Err(BlockError::Io)}
    fn flush(&mut self)->Result<(),BlockError>{Err(BlockError::Io)}
}
struct ReadFile{calls:usize}
impl Consumer for ReadFile{
    type Output=();
    fn consume<D:BlockDevice,A:RootAuthority>(&mut self,storage:&mut Storage<'_,D>,root:&mut A,
        key:&DataKey,slots:u64)->Result<(),Error>{
        self.calls+=1;
        let mut view=ReadView::open(storage,root,key,Identity{uid:0,gid:0,groups:&[]},1,slots)
            .map_err(|_|Error::Authentication)?;
        let mut out=[0;14];
        assert_eq!(view.read("/persistent",0,&mut out).map_err(|_|Error::Authentication)?,14);
        assert_eq!(&out,b"before restart");Ok(())
    }
}

pub(super) fn run(b:&Base<'_>,selector:&Extension,selector_bundle:&SignedEnvelope<'_>,
    selector_secrets:&dyn Fn()->BootstrapSecrets,custody:&Path,create:bool){
    let dir=b.dir;
    let image=dir.join("boot-custody.img");
    let socket=||Socket{path:dir.join("tpm.sock"),fenced:false};
    let tail=(b.media.blocks-AREA_BLOCKS) as usize*BLOCK_SIZE;
    if create{
        let descriptor=Descriptor{profile:b.profile.clone(),media:b.media.clone(),
            inventory:b.inventory.clone(),selector:selector.clone(),media_pin:b.authorized,
            inventory_pin:bytes32(dir,"ota-extension-pin"),selector_pin:bytes32(dir,"selector-extension-pin"),
            keys:b.keys.to_vec(),signature:b.signature.to_vec(),
            bundles:core::array::from_fn(|i|match i{
                0..=7=>Bundle::new(&b.bundles[i]),8=>Bundle::new(b.bootstrap),
                9=>Bundle::new((b.extra)().bundle),_=>Bundle::new(selector_bundle)})};
        let bytes=descriptor.encode().unwrap();
        assert!(Descriptor::decode(&bytes).unwrap().encode().unwrap()==bytes);
        for n in [0,11,12,100,bytes.len()-1]{assert!(Descriptor::decode(&bytes[..n]).is_err());}
        let secrets=BootSecrets{base:(b.secrets)(),inventory:(b.extra)().secrets,selector:selector_secrets()};
        let (mut ring,unlocked,recovery)=Keyring::create(b.profile.config.request.device,
            digest(&bytes),1,&secrets).unwrap();
        let known=dir.join("boot-pcr4").exists();
        let pcrs=if known{
            Pcrs::expected(&[(4,bytes32(dir,"boot-pcr4")),(11,bytes32(dir,"boot-pcr11"))]).unwrap()
        }else{
            let now=Pcrs::read(&mut socket(),(1<<4)|(1<<11)).unwrap();
            let same=[(4,*now.value(4).unwrap()),(11,*now.value(11).unwrap())];
            assert_eq!(Pcrs::expected(&same).unwrap(),now);
            assert!(Pcrs::expected(&[same[1],same[0]]).is_err());
            now
        };
        unlocked.enroll_tpm(&mut ring,0,&mut socket(),&pcrs).unwrap();
        let area=Area::create(&bytes,&ring).unwrap();
        assert_eq!(area.unlock_with_tpm(&mut socket()).is_ok(),!known);
        fs::write(dir.join("boot-root-recovery"),recovery.to_text().as_bytes()).unwrap();
        // The custody image under test elsewhere keeps its own guard pages.
        let mut disk=fs::read(custody).unwrap();
        disk[tail..].copy_from_slice(area.encode());
        fs::write(&image,&disk).unwrap();
    }
    let custody_before=fs::read(&image).unwrap();
    let payload=dir.join("media-primary.img");let payload_before=fs::read(&payload).unwrap();
    let text=fs::read_to_string(dir.join("boot-root-recovery")).unwrap();
    let key=RecoveryKey::parse(&text).unwrap();
    let area=Area::parse(custody_before[tail..].to_vec()).unwrap();
    let mount=|payload:&Path,consumer:&mut ReadFile|{
        let (descriptor,_,secrets)=area.unlock_with_recovery(&key).unwrap();
        let mut custody=ReadOnly(Image::open(&image,descriptor.media.blocks,false));
        let mut payload=ReadOnly(Image::open(payload,descriptor.profile.geometry.device_blocks(),false));
        descriptor.mount(&mut custody,&mut payload,socket(),secrets,consumer)
    };
    let mut reader=ReadFile{calls:0};
    mount(&payload,&mut reader).unwrap();assert_eq!(reader.calls,1);
    // An older copy of the root disk, with the current custody and TPM.
    assert!(mount(&dir.join("media-primary-before-write.img"),&mut reader).is_err());
    assert_eq!(reader.calls,1);
    // One damaged keyring copy is not fatal, two are; and the keyring does
    // not open for a descriptor it was not made for.
    let ring=custody_before.len()-BLOCK_SIZE;
    let damaged=|at:&[usize]|{
        let mut bytes=custody_before.clone();for &n in at{bytes[n]^=1;}
        Area::parse(bytes[tail..].to_vec()).and_then(|a|a.unlock_with_recovery(&key)).map(|_|())
    };
    for at in [ring+100,ring-BLOCK_SIZE+100]{damaged(&[at]).unwrap();}
    assert!(damaged(&[ring+100,ring-BLOCK_SIZE+100]).is_err());
    for at in [tail,tail+9,tail+12,tail+200,tail+5000]{assert!(damaged(&[at]).is_err());}
    assert!(fs::read(&image).unwrap()==custody_before);
    assert!(fs::read(&payload).unwrap()==payload_before);
}
