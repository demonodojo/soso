//! Docker/OCI image references, deliberately separate from container names
//! and filesystem paths. Pure no_std code shared by Compose and Socker.
use alloc::{format, string::{String, ToString}, vec::Vec};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageRef {
    pub registry: String,
    pub repository: String,
    pub tag: Option<String>,
    pub digest: Option<String>,
}

fn alnum(b: u8) -> bool {
    b.is_ascii_lowercase() || b.is_ascii_digit()
}

fn repository_part(part: &str) -> bool {
    let b = part.as_bytes();
    let mut i = 0;
    while i < b.len() && alnum(b[i]) { i += 1; }
    if i == 0 { return false; }
    while i < b.len() {
        match b[i] {
            b'.' => i += 1,
            b'_' => {
                i += 1;
                if b.get(i) == Some(&b'_') { i += 1; }
            }
            b'-' => {
                while b.get(i) == Some(&b'-') { i += 1; }
            }
            _ => return false,
        }
        let start = i;
        while i < b.len() && alnum(b[i]) { i += 1; }
        if i == start { return false; }
    }
    true
}

fn valid_tag(tag: &str) -> bool {
    !tag.is_empty() && tag.len() <= 128
        && tag.bytes().enumerate().all(|(i, b)| {
            b.is_ascii_alphanumeric() || b == b'_' || i > 0 && matches!(b, b'.' | b'-')
        })
}

fn registry_name(registry: &str) -> Result<String, String> {
    let (host, port) = match registry.split_once(':') {
        Some((host, port)) => {
            if port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()) {
                return Err("invalid registry port (IPv6 registries not supported yet)".into());
            }
            let port = port.parse::<u16>().map_err(|_| "invalid registry port")?;
            if port == 0 { return Err("invalid registry port".into()); }
            (host, Some(port))
        }
        None => (registry, None),
    };
    if host.len() > 253 || host.split('.').any(|label| {
        label.is_empty() || label.len() > 63 || label.starts_with('-') || label.ends_with('-')
            || !label.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
    }) {
        return Err("invalid registry host".into());
    }
    let host = host.to_ascii_lowercase();
    let host = if host == "index.docker.io" { "docker.io".into() } else { host };
    Ok(match port {
        Some(port) => format!("{host}:{port}"),
        None => host,
    })
}

impl ImageRef {
    pub fn parse(input: &str) -> Result<Self, String> {
        if input.is_empty() || input.len() > 512 || !input.is_ascii() {
            return Err("invalid image reference length or encoding".into());
        }
        let (name, digest) = match input.split_once('@') {
            Some((name, digest)) => {
                let hex = digest.strip_prefix("sha256:").ok_or("only sha256 digests are supported")?;
                if hex.len() != 64 || !hex.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) {
                    return Err("invalid sha256 digest".into());
                }
                (name, Some(digest.to_string()))
            }
            None => (input, None),
        };
        let last = name.rsplit('/').next().unwrap_or("");
        let (name, tag) = if let Some((_, tag)) = last.split_once(':') {
            if !valid_tag(tag) { return Err("invalid image tag".into()); }
            (&name[..name.len() - tag.len() - 1], Some(tag.to_string()))
        } else {
            (name, None)
        };
        let (registry, repository) = match name.split_once('/') {
            Some((first, rest)) if first.contains('.') || first.contains(':')
                || first.eq_ignore_ascii_case("localhost") => (registry_name(first)?, rest),
            _ => ("docker.io".into(), name),
        };
        let repository = if registry == "docker.io" && !repository.contains('/') {
            format!("library/{repository}")
        } else {
            repository.to_string()
        };
        if repository.len() > 255 || repository.split('/').any(|p| !repository_part(p)) {
            return Err("invalid image repository".into());
        }
        let tag = if tag.is_none() && digest.is_none() { Some("latest".into()) } else { tag };
        Ok(Self { registry, repository, tag, digest })
    }

    pub fn canonical(&self) -> String {
        let mut s = format!("{}/{}", self.registry, self.repository);
        if let Some(tag) = &self.tag { s.push(':'); s.push_str(tag); }
        if let Some(digest) = &self.digest { s.push('@'); s.push_str(digest); }
        s
    }

    /// The existing simple latest image directory is retained; qualified
    /// references use a disjoint namespace with an impossible repo component
    /// (@tag). Never resolve a different tag or digest as a fallback.
    pub fn local_tag_dir(&self) -> Result<String, String> {
        if self.digest.is_some() {
            return Err("digest resolution requires verified OCI manifest binding".into());
        }
        let tag = self.tag.as_deref().ok_or("missing image tag")?;
        if self.registry == "docker.io" && tag == "latest" {
            if let Some(name) = self.repository.strip_prefix("library/") {
                if crate::nombre_valido(name).is_ok() {
                    return Ok(format!("{}/{name}", crate::DIR_IMAGENES));
                }
            }
        }
        // Split the registry host and port into different path components to
        // avoid depending on colon support in on-disk filenames.
        let registry = self.registry.replace(':', "@");
        Ok(format!("{}/.oci/{registry}/{}/@tag/{tag}", crate::DIR_IMAGENES, self.repository))
    }
}

/// Rebuilds of a tag live next to its first content, which is version 0:
/// `DIR/rootfs`, then `DIR/.versiones/N/rootfs`. `DIR/.versiones/actual` names
/// the version new containers use. A container records the exact layer it was
/// created with, so a rebuild never changes the files under an existing one.
pub const VERSIONES: &str = ".versiones";

pub fn dir_version(dir: &str, version: u32) -> String {
    if version == 0 { String::from(dir) } else { format!("{dir}/{VERSIONES}/{version}") }
}

/// Strict decimal without sign, spaces or leading zeros. Used both for the
/// pointer and for directory names.
pub fn numero_version(texto: &str) -> Option<u32> {
    let n = texto.parse::<u32>().ok()?;
    (format!("{n}") == texto).then_some(n)
}

/// Version of `dir` that owns this layer path, if any.
pub fn version_de_capa(dir: &str, capa: &str) -> Option<u32> {
    let resto = capa.strip_prefix(dir)?.strip_suffix("/rootfs")?;
    if resto.is_empty() { return Some(0); }
    let n = resto.strip_prefix('/')?.strip_prefix(VERSIONES)?.strip_prefix('/')?;
    numero_version(n).filter(|n| *n > 0)
}

/// Versions that may be deleted: neither current, nor the one before it, nor
/// the layer of any container.
pub fn versiones_sobrantes(dir: &str, existentes: &[u32], actual: u32, capas: &[String]) -> Vec<u32> {
    let anterior = existentes.iter().copied().filter(|n| *n < actual).max();
    existentes.iter().copied().filter(|n| *n < actual && Some(*n) != anterior
        && !capas.iter().any(|c| version_de_capa(dir, c) == Some(*n))).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn canonical_aliases_and_isolation() {
        let a = ImageRef::parse("alpine").unwrap();
        assert_eq!(a.canonical(), "docker.io/library/alpine:latest");
        for alias in ["alpine:latest", "library/alpine", "docker.io/alpine", "index.docker.io/library/alpine:latest"] {
            assert_eq!(a, ImageRef::parse(alias).unwrap());
        }
        assert_eq!(a.local_tag_dir().unwrap(), "/var/imagenes/alpine");
        let b = ImageRef::parse("alpine:3.22").unwrap();
        assert_ne!(a.local_tag_dir(), b.local_tag_dir());
        assert_eq!(b, ImageRef::parse("docker.io/library/alpine:3.22").unwrap());
        let c = ImageRef::parse("localhost:5000/team/app:RC_1").unwrap();
        assert_eq!(c.canonical(), "localhost:5000/team/app:RC_1");
        assert_ne!(c.local_tag_dir(), ImageRef::parse("localhost:5001/team/app:RC_1").unwrap().local_tag_dir());
        assert_ne!(c.local_tag_dir(), ImageRef::parse("localhost:5000/team/app/rc_1:latest").unwrap().local_tag_dir());
    }

    #[test]
    fn versions_are_exact_and_used_ones_are_kept() {
        let d = "/var/imagenes/app";
        assert_eq!(dir_version(d, 0), d);
        for n in [0, 1, 12] {
            assert_eq!(version_de_capa(d, &format!("{}/rootfs", dir_version(d, n))), Some(n));
        }
        for otra in ["/var/imagenes/app", "/var/imagenes/app2/rootfs", "/var/imagenes/app/.versiones/0/rootfs",
                     "/var/imagenes/app/.versiones/01/rootfs", "/var/imagenes/app/.versiones/1", "/var/imagenes/app/x/rootfs"] {
            assert_eq!(version_de_capa(d, otra), None, "{otra}");
        }
        for malo in ["", "+1", "01", " 1", "1\n", "actual"] { assert_eq!(numero_version(malo), None); }
        let capas = [format!("{d}/.versiones/1/rootfs"), String::from("/var/imagenes/otra/rootfs")];
        assert_eq!(versiones_sobrantes(d, &[0, 1, 2, 3, 4], 4, &capas), [0, 2]);
        assert!(versiones_sobrantes(d, &[0, 1], 1, &[]).is_empty());
        // An unpublished newer version is not ours to delete.
        assert_eq!(versiones_sobrantes(d, &[0, 1, 2, 5], 2, &[]), [0]);
    }

    #[test]
    fn invalid_paths_and_digests() {
        for bad in ["", "/alpine", "../alpine", "foo/../bar", "foo//bar", "https://foo/bar",
                    "foo:bad:tag", "foo:", "foo:..", "foo/.bar", "foo/Bar", "foo@sha256:123",
                    "host:0/repo", "host:65536/repo", "host:abc/repo", "foo\\bar", "foo\nbar",
                    "foo@tag", "foo/__bar", "foo/a..b", "foo/a___b", "foo:bad tag"] {
            assert!(ImageRef::parse(bad).is_err(), "{bad}");
        }
        let digest = format!("alpine@sha256:{}", "a".repeat(64));
        let r = ImageRef::parse(&digest).unwrap();
        assert_eq!(r.canonical(), format!("docker.io/library/{digest}"));
        assert!(r.local_tag_dir().is_err());
    }
}
