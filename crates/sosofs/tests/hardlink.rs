#![cfg(feature="std")]
use sosofs::{Sosofs,FsError};
use sosofs::layout::ROOT_INODE;
use block_dev::MemBlockDevice;

fn empty(name:&str)->Sosofs<MemBlockDevice>{
    let dir=std::path::PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(name);
    let _=std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let mut dev=MemBlockDevice::new(2048);
    sosofs::builder::build_image(&dir,&mut dev).unwrap();
    Sosofs::mount(dev).unwrap()
}

#[test]
fn shared_identity_and_lifetime(){
    let mut fs=empty("hardlink-identity");
    let r=ROOT_INODE;
    let d=fs.mkdir(r,"d",0).unwrap();
    let ino=fs.create_file(r,"a",b"old",0).unwrap();
    assert_eq!(fs.stat_inode(ino).unwrap().nlink(),1);
    fs.link(ino,d,"b").unwrap();
    fs.link(ino,r,"c").unwrap();
    assert_eq!(fs.lookup(d,"b"),Ok(ino));
    assert_eq!(fs.stat_inode(ino).unwrap().nlink(),3);
    fs.replace_contents(ino,b"new contents",1).unwrap();
    fs.append_file(ino,b"!",2).unwrap();
    fs.truncate_file(ino,3,3).unwrap();
    fs.set_mtime(ino,4).unwrap();
    fs.rename(d,"b",d,"moved",5).unwrap();
    let mut fs=Sosofs::mount(fs.into_device()).unwrap();
    assert_eq!(fs.lookup(d,"moved"),Ok(ino));
    assert_eq!(fs.read_file(ino).unwrap(),b"new");
    assert_eq!(fs.stat_inode(ino).unwrap().nlink(),3);
    fs.unlink(r,"a").unwrap();
    fs.unlink(r,"c").unwrap();
    assert_eq!(fs.stat_inode(ino).unwrap().nlink(),1);
    assert_eq!(fs.read_file(ino).unwrap(),b"new");
    fs.unlink(d,"moved").unwrap();
    assert!(matches!(fs.stat_inode(ino),Err(FsError::NotFound)));
}

#[test]
fn reject_invalid_and_preserve_legacy_replacement(){
    let mut fs=empty("hardlink-invalid");
    let r=ROOT_INODE;
    let ino=fs.create_file(r,"a",b"old",0).unwrap();
    let d=fs.mkdir(r,"dir",0).unwrap();
    assert_eq!(fs.link(d,r,"bad"),Err(FsError::NotAFile));
    assert_eq!(fs.link(ino,r,"a"),Err(FsError::Exists));
    assert!(fs.link(ino,r,"../escape").is_err());
    assert_eq!(fs.stat_inode(ino).unwrap().nlink(),1);
    fs.link(ino,r,"b").unwrap();
    let replacement=fs.create_file(r,"a",b"replacement",1).unwrap();
    assert_ne!(replacement,ino);
    assert_eq!(fs.lookup(r,"b"),Ok(ino));
    assert_eq!(fs.read_file(ino).unwrap(),b"old");
    assert_eq!(fs.stat_inode(ino).unwrap().nlink(),1);
    assert_eq!(fs.read_file(replacement).unwrap(),b"replacement");
}

#[test]
fn failed_replacement_keeps_data_and_links(){
    let mut fs=empty("hardlink-nospace");
    let r=ROOT_INODE;
    let ino=fs.create_file(r,"a",b"original",0).unwrap();
    fs.link(ino,r,"b").unwrap();
    assert!(fs.replace_contents(ino,&vec![1;9*1024*1024],1).is_err());
    let mut fs=Sosofs::mount(fs.into_device()).unwrap();
    assert_eq!(fs.lookup(r,"a"),Ok(ino));
    assert_eq!(fs.lookup(r,"b"),Ok(ino));
    assert_eq!(fs.stat_inode(ino).unwrap().nlink(),2);
    assert_eq!(fs.read_file(ino).unwrap(),b"original");
}
