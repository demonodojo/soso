//! mkfs-soso: crea una imagen sosofs a partir de un directorio.
//!
//! Uso: mkfs-soso [--v12] [--capa RUTA=DIR]... <directorio> <imagen> [tamaño_MiB] [clave_pública_autorizada]
//!
//! `--capa share/paquetes-prueba=target/capas/paquetes-prueba` monta un
//! directorio del host en esa ruta de la imagen sin copiarlo al árbol base:
//! así lo generado (fixtures de pruebas) vive fuera del repositorio.
//!
//! Antes de construir la imagen inyecta en `<directorio>/etc`:
//! - `ssh_host_key`: semilla ed25519 de 32 bytes (persistente: solo se
//!   genera si no existe, para que la host key no cambie entre mkfs).
//! - `ssh_host_mldsa`: semilla ML-DSA-65 de 32 bytes (misma regla).
//! - `authorized_key`: los 32 bytes de la clave pública ed25519 indicada
//!   (extraídos de su formato OpenSSH), si se pasa una.

use block_dev::{BLOCK_SIZE, FileBlockDevice, BlockDevice};
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::process::exit;

fn main() {
    let mut capas: Vec<(String, std::path::PathBuf)> = Vec::new();
    let mut args: Vec<String> = Vec::new();
    let mut v12 = false;
    let mut it = std::env::args();
    args.extend(it.next());
    while let Some(a) = it.next() {
        if a == "--v12" {
            v12 = true;
            continue;
        }
        let spec = if a == "--capa" {
            it.next()
        } else if let Some(v) = a.strip_prefix("--capa=") {
            Some(v.to_string())
        } else {
            args.push(a);
            continue;
        };
        let Some((ruta, dir)) = spec.as_deref().and_then(|s| s.split_once('=')) else {
            eprintln!("mkfs-soso: --capa espera RUTA=DIR");
            exit(2);
        };
        capas.push((ruta.to_string(), dir.into()));
    }
    if args.len() < 3 || args.len() > 5 || args.iter().skip(1).any(|s| s.starts_with("--")) {
        eprintln!("uso: mkfs-soso [--v12] [--capa RUTA=DIR]... <directorio> <imagen> [tamaño_MiB] [clave_pública]");
        exit(2);
    }
    let src = Path::new(&args[1]);
    let img = Path::new(&args[2]);
    let mib: u64 = args.get(3).map_or(64, |s| s.parse().expect("tamaño inválido"));
    let blocks = mib.checked_mul(1024 * 1024 / BLOCK_SIZE as u64).filter(|b| *b >= 4).unwrap_or_else(|| {
        eprintln!("mkfs-soso: tamaño inválido"); exit(2);
    });

    if v12 && std::fs::symlink_metadata(img).is_ok() {
        eprintln!("mkfs-soso: --v12 requiere una imagen nueva"); exit(1);
    }
    inyectar_claves(src, args.get(4).map(String::as_str));
    let capas: Vec<(&str, &Path)> = capas.iter().map(|(r, d)| (r.as_str(), d.as_path())).collect();
    if v12 {
        match fresh_v12(src, &capas, img, blocks) {
            Ok(stats) => println!("sosofs v12: {} inodes, {}/{} bloques usados -> {} (experimental)",stats.inodes,stats.blocks_used,stats.block_count,img.display()),
            Err(e) => { eprintln!("mkfs-soso: {e}"); exit(1); }
        }
        return;
    }

    let mut dev = FileBlockDevice::create_checked(img, blocks, reject_protected_image).unwrap_or_else(|e| {
        eprintln!("mkfs-soso: no se pudo crear {}: {e}", img.display());
        exit(1);
    });
    match sosofs::builder::build_image_with_layers(src, &capas, &mut dev) {
        Ok(stats) => {
            println!(
                "sosofs: {} inodes, {}/{} bloques usados ({} MiB) -> {}",
                stats.inodes,
                stats.blocks_used,
                stats.block_count,
                stats.blocks_used * BLOCK_SIZE as u64 / (1024 * 1024),
                img.display()
            );
        }
        Err(e) => {
            eprintln!("mkfs-soso: {e:?}");
            exit(1);
        }
    }
}

/// Publish a verified fresh image without ever truncating the destination.
fn fresh_v12(src: &Path, capas: &[(&str,&Path)], img: &Path, blocks:u64)
    -> Result<sosofs::builder::BuildStats,String> {
    use std::fs::{File,OpenOptions};
    let parent=img.parent().filter(|p|!p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    struct Temp(std::path::PathBuf);
    impl Drop for Temp { fn drop(&mut self) { let _=std::fs::remove_file(&self.0); } }
    let bytes=blocks.checked_mul(BLOCK_SIZE as u64).ok_or("image size overflow")?;
    let mut temporary=None;
    for n in 0..128 {
        let path=parent.join(format!(".mkfs-v12-{}-{n}.tmp",std::process::id()));
        let mut opts=OpenOptions::new();
        opts.read(true).write(true).create_new(true);
        #[cfg(unix)]
        { use std::os::unix::fs::OpenOptionsExt; opts.mode(0o600); }
        match opts.open(&path) {
            Ok(file)=>{temporary=Some((Temp(path),file));break;}
            Err(e) if e.kind()==std::io::ErrorKind::AlreadyExists=>continue,
            Err(e)=>return Err(e.to_string()),
        }
    }
    let (temp,file)=temporary.ok_or("cannot create staging image")?;
    file.set_len(bytes).map_err(|e|e.to_string())?;
    // The staging handle is private; never reopen or truncate the output.
    struct Disk { file:File, blocks:u64 }
    impl BlockDevice for Disk {
        fn block_count(&self)->u64 {self.blocks}
        fn read_block(&mut self,b:u64,out:&mut block_dev::Block)->Result<(),block_dev::BlockError>{
            if b>=self.blocks{return Err(block_dev::BlockError::OutOfRange);}
            self.file.seek(SeekFrom::Start(b*BLOCK_SIZE as u64)).and_then(|_|self.file.read_exact(out))
                .map_err(|_|block_dev::BlockError::Io)
        }
        fn write_block(&mut self,b:u64,data:&block_dev::Block)->Result<(),block_dev::BlockError>{
            use std::io::Write;
            if b>=self.blocks{return Err(block_dev::BlockError::OutOfRange);}
            self.file.seek(SeekFrom::Start(b*BLOCK_SIZE as u64)).and_then(|_|self.file.write_all(data))
                .map_err(|_|block_dev::BlockError::Io)
        }
        fn flush(&mut self)->Result<(),block_dev::BlockError>{
            self.file.sync_all().map_err(|_|block_dev::BlockError::Io)
        }
    }
    let mut disk=Disk{file,blocks};
    let stats=sosofs::builder::build_v12_image_with_layers(src,capas,&mut disk,
        &sosofs::policy::ProductionPolicy::default()).map_err(|e|format!("{e:?}"))?;
    let report=sosofs::migration::check_v12(disk,sosofs::migration::OFFLINE_LIMIT)
        .map_err(|e|format!("verification: {e:?}"))?;
    if report.unreferenced_blocks!=0 {return Err("unexpected leaked allocations".into());}
    std::fs::hard_link(&temp.0,img).map_err(|e|format!("publish new image: {e}"))?;
    #[cfg(unix)]
    File::open(parent).and_then(|f|f.sync_all()).map_err(|e|format!("image published; directory sync failed: {e}"))?;
    Ok(stats)
}

/// Refuse to reinitialize protected formats, even with a torn CRC or a
/// mixed pair of superblocks. Inspect the same opened handle as mkfs uses.
fn reject_protected_image(file: &mut std::fs::File) -> std::io::Result<()> {
    let len = file.metadata()?.len();
    for offset in [0, BLOCK_SIZE as u64] {
        if len < offset + 8 { continue; }
        let mut marker = [0; 8];
        file.seek(SeekFrom::Start(offset))?;
        file.read_exact(&mut marker)?;
        if sosofs::layout::protects_against_reinitialization(&marker) {
            return Err(std::io::Error::new(std::io::ErrorKind::PermissionDenied,
                "SosoFS migration or newer format: refusing reinitialization"));
        }
    }
    Ok(())
}

#[cfg(test)]
mod migration_tests {
    use super::*;
    #[test]
    fn mkfs_fresh_v12_publishes_only_verified_new_image() {
        let dir=std::env::temp_dir().join(format!("mkfs-fresh-v12-{}",std::process::id()));
        let _=std::fs::remove_dir_all(&dir);
        std::fs::create_dir(&dir).unwrap();
        let tree=dir.join("tree");
        std::fs::create_dir(&tree).unwrap();
        std::fs::write(tree.join("data"),b"preserved").unwrap();
        let image=dir.join("new.img");
        fresh_v12(&tree,&[],&image,128).unwrap();
        let before=std::fs::read(&image).unwrap();
        assert!(fresh_v12(&tree,&[],&image,128).is_err());
        assert_eq!(std::fs::read(&image).unwrap(),before);
        let invalid=dir.join("invalid.img");
        assert!(fresh_v12(&tree,&[],&invalid,2).is_err());
        assert!(!invalid.exists());
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(),2);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn mkfs_does_not_truncate_either_protected_superblock() {
        let path = std::env::temp_dir().join(format!("mkfs-protected-{}.img", std::process::id()));
        for slot in 0..2 {
            for marker in [sosofs::layout::MAGIC_V12, sosofs::layout::MAGIC_MIGRATING, *b"SOSOFS99"] {
                let mut bytes = vec![0u8; BLOCK_SIZE * 2];
                bytes[..8].copy_from_slice(&sosofs::layout::MAGIC);
                bytes[slot * BLOCK_SIZE..slot * BLOCK_SIZE + 8].copy_from_slice(&marker);
                std::fs::write(&path, &bytes).unwrap();
                assert!(FileBlockDevice::create_checked(&path, 8, reject_protected_image).is_err());
                assert_eq!(std::fs::read(&path).unwrap(), bytes);
            }
        }
        let _ = std::fs::remove_file(&path);
    }
}

/// Escribe la host key (si falta) y la clave autorizada (si se pasa) en
/// `<src>/etc`, para que `build_image` las incluya en la imagen.
fn inyectar_claves(src: &Path, pubkey_path: Option<&str>) {
    let etc = src.join("etc");
    std::fs::create_dir_all(&etc).expect("no se pudo crear <rootfs>/etc");

    // Host key: 32 bytes aleatorios, persistente.
    let host_key = etc.join("ssh_host_key");
    if !host_key.exists() {
        let mut seed = [0u8; 32];
        std::fs::File::open("/dev/urandom")
            .and_then(|mut f| f.read_exact(&mut seed))
            .expect("no se pudo leer /dev/urandom");
        std::fs::write(&host_key, seed).expect("no se pudo escribir ssh_host_key");
        println!("mkfs-soso: host key ed25519 generada -> etc/ssh_host_key");
    }

    let host_mldsa = etc.join("ssh_host_mldsa");
    if !host_mldsa.exists() {
        let mut seed = [0u8; 32];
        std::fs::File::open("/dev/urandom")
            .and_then(|mut f| f.read_exact(&mut seed))
            .expect("no se pudo leer /dev/urandom");
        std::fs::write(&host_mldsa, seed).expect("no se pudo escribir ssh_host_mldsa");
        println!("mkfs-soso: host key ML-DSA-65 generada -> etc/ssh_host_mldsa");
    }

    // Clave autorizada: extraer los 32 bytes de la clave pública OpenSSH.
    if let Some(path) = pubkey_path {
        match leer_pubkey_ed25519(path) {
            Ok(key) => {
                std::fs::write(etc.join("authorized_key"), key)
                    .expect("no se pudo escribir authorized_key");
                println!("mkfs-soso: clave autorizada desde {path} -> etc/authorized_key");
            }
            Err(e) => {
                eprintln!("mkfs-soso: aviso: no pude leer la clave pública {path}: {e}");
            }
        }
    }
}

/// Extrae los 32 bytes de una clave pública ed25519 en formato OpenSSH
/// ("ssh-ed25519 <base64> [comentario]"). El blob base64 es:
/// u32(len) "ssh-ed25519" u32(32) <32 bytes>. Devolvemos esos 32 bytes.
fn leer_pubkey_ed25519(path: &str) -> Result<[u8; 32], String> {
    let contenido = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
    let campo = contenido
        .split_whitespace()
        .nth(1)
        .ok_or("formato de clave pública inesperado")?;
    let blob = base64_decode(campo)?;
    // Estructura: [4] len="ssh-ed25519"(11) + "ssh-ed25519" + [4] 32 + [32]
    if blob.len() < 4 + 11 + 4 + 32 {
        return Err("blob demasiado corto".into());
    }
    let tipo = &blob[4..4 + 11];
    if tipo != b"ssh-ed25519" {
        return Err("la clave no es ed25519".into());
    }
    let mut key = [0u8; 32];
    key.copy_from_slice(&blob[blob.len() - 32..]);
    Ok(key)
}

/// Decodificador base64 estándar (suficiente para claves OpenSSH).
fn base64_decode(s: &str) -> Result<Vec<u8>, String> {
    fn val(c: u8) -> Option<u8> {
        match c {
            b'A'..=b'Z' => Some(c - b'A'),
            b'a'..=b'z' => Some(c - b'a' + 26),
            b'0'..=b'9' => Some(c - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    let mut out = Vec::new();
    let mut acc = 0u32;
    let mut bits = 0u32;
    for &c in s.trim().as_bytes() {
        if c == b'=' {
            break;
        }
        let v = val(c).ok_or("carácter base64 inválido")? as u32;
        acc = (acc << 6) | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    Ok(out)
}
