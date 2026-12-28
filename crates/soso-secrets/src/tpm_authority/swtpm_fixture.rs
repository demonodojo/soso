//! Run only through scripts/test-swtpm-pool.sh on an isolated emulator.
//! The provisioning process pins the NV definition and random test auth.
//! Tests raw transport persistence, not hybrid-custody provisioning or QEMU.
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
