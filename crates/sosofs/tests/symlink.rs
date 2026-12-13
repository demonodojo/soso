#![cfg(feature = "std")]

use block_dev::MemBlockDevice;
use sosofs::{FsError,Sosofs};
use sosofs::builder::build_image;
use sosofs::layout::{ROOT_INODE,FT_SYMLINK};

fn empty(name:&str)->Sosofs<MemBlockDevice>{
    let dir=std::path::PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(name);
    let _=std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let mut dev=MemBlockDevice::new(4096);
    build_image(&dir,&mut dev).unwrap();
    Sosofs::mount(dev).unwrap()
}

#[test]
fn symlink_persistence_and_scope(){
    let mut fs=empty("symlink-scope");
    let r=ROOT_INODE;
    let host=fs.create_file(r,"secret",b"host",0).unwrap();
    let jail=fs.mkdir(r,"jail",0).unwrap();
    let inside=fs.create_file(jail,"secret",b"guest",0).unwrap();
    let bin=fs.mkdir(jail,"bin",0).unwrap();
    let abs=fs.symlink(bin,"abs","/secret",0).unwrap();
    let rel=fs.symlink(bin,"rel","../secret",0).unwrap();
    fs.symlink(bin,"escape","../../secret",0).unwrap();
    fs.symlink(jail,"dir","bin",0).unwrap();
    fs.symlink(bin,"dangling","missing",0).unwrap();
    fs.symlink(bin,"loop-a","loop-b",0).unwrap();
    fs.symlink(bin,"loop-b","loop-a",0).unwrap();
    assert_eq!(fs.resolve_scoped(jail,"/bin/abs",true),Ok(inside));
    assert_eq!(fs.resolve_scoped(jail,"/bin/rel",true),Ok(inside));
    assert_eq!(fs.resolve_scoped(jail,"/bin/escape",true),Ok(inside));
    assert_eq!(fs.resolve_scoped(jail,"/dir/rel",true),Ok(inside));
    assert_eq!(fs.resolve_scoped(jail,"/bin/rel",false),Ok(rel));
    assert_eq!(fs.resolve_scoped(jail,"/bin/dangling",true),Err(FsError::NotFound));
    assert_eq!(fs.resolve_scoped(jail,"/bin/loop-a",true),Err(FsError::SymlinkLoop));
    assert_eq!(fs.stat_inode(abs).unwrap().file_type,FT_SYMLINK);
    assert_eq!(fs.readlink(abs).unwrap(),"/secret");
    assert_eq!(fs.read_file(abs),Err(FsError::NotAFile));
    assert_eq!(fs.symlink(bin,"abs","other",0),Err(FsError::Exists));
    fs.rename(bin,"rel",bin,"renamed",1).unwrap();
    let mut fs=Sosofs::mount(fs.into_device()).unwrap();
    assert_eq!(fs.readlink(rel).unwrap(),"../secret");
    assert_eq!(fs.resolve_scoped(jail,"/bin/renamed",true),Ok(inside));
    fs.unlink(bin,"renamed").unwrap();
    assert_eq!(fs.read_file(inside).unwrap(),b"guest");
    assert_eq!(fs.read_file(host).unwrap(),b"host");
}

#[cfg(unix)]
#[test]
fn builder_preserves_links_without_following_host(){
    use std::os::unix::fs::symlink;
    let dir=std::path::PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("symlink-builder");
    let _=std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("target"),b"data").unwrap();
    symlink("target",dir.join("relative")).unwrap();
    symlink("/does-not-exist",dir.join("dangling")).unwrap();
    let mut dev=MemBlockDevice::new(4096);
    build_image(&dir,&mut dev).unwrap();
    let mut fs=Sosofs::mount(dev).unwrap();
    let ino=fs.resolve_scoped(ROOT_INODE,"relative",false).unwrap();
    assert_eq!(fs.readlink(ino).unwrap(),"target");
    let target=fs.resolve_scoped(ROOT_INODE,"relative",true).unwrap();
    assert_eq!(fs.read_file(target).unwrap(),b"data");
    let dangling=fs.resolve_scoped(ROOT_INODE,"dangling",false).unwrap();
    assert_eq!(fs.readlink(dangling).unwrap(),"/does-not-exist");
}
