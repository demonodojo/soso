//! Keep all untrusted names out of the scratch object store. Publish only
//! after every layer, metadata field and link has been checked.
use super::*;
use alloc::collections::BTreeMap;
use core_::{image_ref::ImageRef, oci_layer::{Encoding, MAX_EXPANDED},
    oci_manifest::ImagePlan, oci_tree::{self, Node, Tree}};

struct Scratch(String);
impl Drop for Scratch {
    fn drop(&mut self) { borrar_arbol(&self.0); }
}

fn directory(path: &str) -> Result<(), String> {
    let mut st = abi::Stat::default();
    if sys::lstat(path, &mut st) == -abi::ENOENT && sys::mkdir(path) < 0 {
        return Err("cannot create OCI directory".into());
    }
    if sys::lstat(path, &mut st) < 0 || st.file_type != abi::FT_DIR {
        return Err("invalid OCI parent directory".into());
    }
    Ok(())
}

pub fn publish(image: &ImageRef, plan: &ImagePlan, config: &[u8], ids: &[String]) -> Result<(), String> {
    let dest = image.local_tag_dir()?;
    let metadata = oci_tree::metadata(config)?;
    if plan.layers.len() != ids.len() { return Err("layer count mismatch".into()); }
    directory(core_::DIR_IMAGENES)?;
    let temp = format!("{}/.pull-{}", core_::DIR_IMAGENES, sys::getpid());
    if sys::mkdir(&temp) < 0 { return Err("cannot claim OCI workspace".into()); }
    let scratch = Scratch(temp);
    let output = format!("{}/image", scratch.0);
    let root = format!("{output}/rootfs");
    directory(&output)?;
    directory(&root)?;
    let mut tree = Tree::default();
    let mut remaining = MAX_EXPANDED;
    for (layer, id) in plan.layers.iter().zip(ids) {
        let encoding = if layer.media_type.ends_with("gzip") { Encoding::Gzip } else { Encoding::Tar };
        let stage = tar_extract::extract(&layer.digest, layer.size, id, encoding, remaining)?;
        remaining = remaining.checked_sub(stage.expanded_size).ok_or("OCI expansion limit")?;
        let source = stage.root();
        tree.apply(&stage.records, |entry, index| {
            let from = format!("{source}/{}", entry.path);
            let to = format!("{}/{index}", scratch.0);
            if sys::rename(&from, &to) < 0 { return Err("cannot retain verified OCI payload".into()); }
            Ok(())
        })?;
    }

    // Lexical order visits each directory before its children. No symlink
    // exists yet, even if an earlier layer contained one at the same path.
    let mut files = BTreeMap::<usize, String>::new();
    for (name, node) in tree.entries() {
        let path = format!("{root}/{name}");
        match node {
            Node::Directory => directory(&path)?,
            Node::File(index) => {
                if let Some(first) = files.get(index) {
                    if sys::link(first, &path) < 0 { return Err("OCI hardlink failed".into()); }
                } else {
                    if sys::rename(&format!("{}/{index}", scratch.0), &path) < 0 {
                        return Err("OCI file placement failed".into());
                    }
                    files.insert(*index, path);
                }
            }
            Node::Symlink(_) => {}
        }
    }
    for (name, node) in tree.entries() {
        if let Node::Symlink(target) = node {
            if sys::symlink(target, &format!("{root}/{name}")) < 0 {
                return Err("OCI symlink failed".into());
            }
        }
    }
    escribir(&format!("{output}/socker-image.txt"), metadata.as_bytes())?;
    escribir(&format!("{output}/config.digest"), plan.config.digest.as_bytes())?;
    let lock = format!("{}/.oci-install.lock", core_::DIR_IMAGENES);
    let fd = sys::open(&lock, abi::O_WRONLY | abi::O_CREAT);
    if fd < 0 { return Err("cannot open image lock".into()); }
    let result = (|| {
        if sys::flock(fd as u64, abi::LOCK_EX) < 0 { return Err(String::from("cannot lock image store")); }
        for (i, _) in dest.match_indices('/') {
            if i > core_::DIR_IMAGENES.len() { directory(&dest[..i])?; }
        }
        let mut st = abi::Stat::default();
        if sys::lstat(&dest, &mut st) != -abi::ENOENT || sys::rename(&output, &dest) < 0 {
            return Err("cannot publish image without replacing an existing tag".into());
        }
        Ok(())
    })();
    let _ = sys::close(fd as u64);
    result
}

/// Offline import of an operator-supplied image manifest and its cached
/// descriptors. The local tag is a destination, never a remote digest claim.
pub fn cached(reference: &str, path: &str) -> Result<u8, String> {
    use core_::oci_manifest::{self, Platform, Selection};
    let image = ImageRef::parse(reference)?;
    image.local_tag_dir()?;
    let platform = Platform::parse("linux/amd64")?;
    let bytes = leer_limitado(path, oci_manifest::MAX_METADATA as usize)
        .ok_or("cannot read local OCI manifest")?;
    let Selection::Image(plan) = oci_manifest::select(&bytes, &platform)? else {
        return Err("select a single image manifest for offline installation".into());
    };
    let config = blob_cache::read_metadata(&plan.config.digest, plan.config.size)?;
    let ids = oci_manifest::config_diff_ids(&config, &platform, plan.layers.len())?;
    publish(&image, &plan, &config, &ids)?;
    println!("{}", image.canonical());
    Ok(0)
}
