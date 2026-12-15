//! Bounded OCI/Docker schema-2 manifest planning, without network or disk I/O.
use alloc::{format, string::String, vec::Vec};
use serde::Deserialize;

pub const MAX_METADATA: u64 = 8 * 1024 * 1024;
pub const MAX_BLOB: u64 = 512 * 1024 * 1024;
pub const MAX_COMPRESSED: u64 = 1024 * 1024 * 1024;
const OCI_INDEX: &str = "application/vnd.oci.image.index.v1+json";
const DOCKER_INDEX: &str = "application/vnd.docker.distribution.manifest.list.v2+json";
const OCI_MANIFEST: &str = "application/vnd.oci.image.manifest.v1+json";
const DOCKER_MANIFEST: &str = "application/vnd.docker.distribution.manifest.v2+json";

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct Platform {
    pub os: String,
    pub architecture: String,
    #[serde(default)]
    pub variant: Option<String>,
    #[serde(default, rename = "os.features")]
    pub os_features: Vec<String>,
}

impl Platform {
    pub fn parse(value: &str) -> Result<Self, String> {
        let os = match value {
            "linux/amd64" => "linux",
            "soso/amd64" => "soso",
            _ => return Err("unsupported platform (linux/amd64 or soso/amd64)".into()),
        };
        Ok(Self { os: os.into(), architecture: "amd64".into(), variant: None,
            os_features: Vec::new() })
    }

    fn matches(&self, candidate: &Self) -> bool {
        self.os == candidate.os && self.architecture == candidate.architecture
            && candidate.variant.as_deref().is_none_or(|v| v.is_empty())
            && candidate.os_features.is_empty()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Descriptor {
    pub media_type: String,
    pub digest: String,
    pub size: u64,
    #[serde(default)]
    pub platform: Option<Platform>,
    #[serde(default)]
    urls: Vec<String>,
    #[serde(default)]
    data: Option<String>,
}

pub fn valid_digest(digest: &str) -> bool {
    digest.strip_prefix("sha256:").is_some_and(|s| s.len() == 64
        && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
}

impl Descriptor {
    fn validate(&self, max: u64) -> Result<(), String> {
        if !valid_digest(&self.digest) || self.size == 0 || self.size > max
            || !self.urls.is_empty() || self.data.is_some() {
            return Err("unsupported or invalid OCI descriptor".into());
        }
        Ok(())
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Document {
    schema_version: u32,
    media_type: String,
    manifests: Option<Vec<Descriptor>>,
    config: Option<Descriptor>,
    layers: Option<Vec<Descriptor>>,
    artifact_type: Option<String>,
    subject: Option<Descriptor>,
}

#[derive(Debug)]
pub struct ImagePlan {
    pub config: Descriptor,
    pub layers: Vec<Descriptor>,
}

#[derive(Debug)]
pub enum Selection {
    Child(Descriptor),
    Image(ImagePlan),
}

/// Exactly one compatible platform is required; unknown/unknown attestations
/// and other architectures are ignored, never used as fallback.
pub fn select(bytes: &[u8], platform: &Platform) -> Result<Selection, String> {
    if bytes.len() as u64 > MAX_METADATA {
        return Err("manifest exceeds limit".into());
    }
    let doc: Document = serde_json::from_slice(bytes).map_err(|_| "invalid OCI manifest JSON")?;
    if doc.schema_version != 2 || doc.artifact_type.is_some() || doc.subject.is_some() {
        return Err("unsupported OCI document".into());
    }
    match doc.media_type.as_str() {
        OCI_INDEX | DOCKER_INDEX => {
            if doc.config.is_some() || doc.layers.is_some() { return Err("ambiguous OCI index".into()); }
            let entries = doc.manifests.ok_or("index missing manifests")?;
            if entries.len() > 1024 { return Err("too many index descriptors".into()); }
            let mut candidates = entries.into_iter().filter(|d| d.platform.as_ref()
                .is_some_and(|p| platform.matches(p)));
            let child = candidates.next().ok_or("no matching platform")?;
            if candidates.next().is_some() { return Err("ambiguous platform selection".into()); }
            child.validate(MAX_METADATA)?;
            if !matches!(child.media_type.as_str(), OCI_MANIFEST | DOCKER_MANIFEST) {
                return Err("nested OCI indexes are not supported".into());
            }
            Ok(Selection::Child(child))
        }
        OCI_MANIFEST | DOCKER_MANIFEST => {
            if doc.manifests.is_some() { return Err("ambiguous image manifest".into()); }
            let config = doc.config.ok_or("manifest missing config")?;
            config.validate(MAX_METADATA)?;
            if !matches!(config.media_type.as_str(),
                "application/vnd.oci.image.config.v1+json" |
                "application/vnd.docker.container.image.v1+json") {
                return Err("unsupported image config media type".into());
            }
            let layers = doc.layers.ok_or("manifest missing layers")?;
            if layers.len() > 128 { return Err("too many layers".into()); }
            let mut total = 0u64;
            for d in &layers {
                d.validate(MAX_BLOB)?;
                if !matches!(d.media_type.as_str(),
                    "application/vnd.oci.image.layer.v1.tar" |
                    "application/vnd.oci.image.layer.v1.tar+gzip" |
                    "application/vnd.docker.image.rootfs.diff.tar.gzip") {
                    return Err("unsupported layer media type".into());
                }
                total = total.checked_add(d.size).ok_or("layer size overflow")?;
                if total > MAX_COMPRESSED { return Err("compressed image exceeds limit".into()); }
            }
            Ok(Selection::Image(ImagePlan { config, layers }))
        }
        _ => Err("unsupported manifest media type".into()),
    }
}

#[derive(Deserialize)]
struct Rootfs {
    #[serde(rename = "type")]
    kind: String,
    diff_ids: Vec<String>,
}

#[derive(Deserialize)]
struct ImageConfig {
    os: String,
    architecture: String,
    variant: Option<String>,
    rootfs: Rootfs,
}

/// Config must agree with the requested platform and layer count.
/// Diff IDs are for the uncompressed byte streams and must be checked
/// during extraction; this function validates only their syntax.
pub fn config_diff_ids(bytes: &[u8], platform: &Platform, layers: usize) -> Result<Vec<String>, String> {
    if bytes.len() as u64 > MAX_METADATA { return Err("config exceeds limit".into()); }
    let c: ImageConfig = serde_json::from_slice(bytes).map_err(|_| "invalid image config JSON")?;
    if c.os != platform.os || c.architecture != platform.architecture
        || c.variant.as_deref().is_some_and(|v| !v.is_empty())
        || c.rootfs.kind != "layers" || c.rootfs.diff_ids.len() != layers
        || !c.rootfs.diff_ids.iter().all(|d| valid_digest(d)) {
        return Err("image config does not match platform or layers".into());
    }
    Ok(c.rootfs.diff_ids)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn desc(media: &str, size: u64) -> serde_json::Value {
        json!({"mediaType":media, "digest":format!("sha256:{}", "a".repeat(64)), "size":size})
    }
    fn select_json(value: &serde_json::Value) -> Result<Selection, String> {
        select(&serde_json::to_vec(value).unwrap(), &Platform::parse("linux/amd64").unwrap())
    }

    #[test]
    fn exact_platform_not_attestation_or_arm() {
        let mut amd = desc(OCI_MANIFEST, 512);
        amd["platform"] = json!({"os":"linux","architecture":"amd64"});
        let mut arm = amd.clone();
        arm["platform"]["architecture"] = json!("arm64");
        let mut attest = amd.clone();
        attest["platform"] = json!({"os":"unknown","architecture":"unknown"});
        let mut index = json!({"schemaVersion":2,"mediaType":OCI_INDEX,"manifests":[arm,attest,amd.clone()]});
        match select_json(&index).unwrap() {
            Selection::Child(d) => assert_eq!(d.size,512),
            _ => panic!("expected child"),
        }
        index["manifests"].as_array_mut().unwrap().push(amd.clone());
        assert!(select_json(&index).is_err());
        index["manifests"] = json!([{"mediaType":OCI_MANIFEST,"digest":amd["digest"],"size":512,
            "platform":{"os":"linux","architecture":"amd64","variant":"v3"}}]);
        assert!(select_json(&index).is_err());
    }

    #[test]
    fn validate_image_plan_and_config() {
        let config = desc("application/vnd.oci.image.config.v1+json", 100);
        let layer = desc("application/vnd.oci.image.layer.v1.tar+gzip", 200);
        let mut doc = json!({"schemaVersion":2,"mediaType":OCI_MANIFEST,"config":config,"layers":[layer]});
        match select_json(&doc).unwrap() {
            Selection::Image(p) => assert_eq!(p.layers[0].size,200),
            _ => panic!("expected plan"),
        }
        doc["layers"][0]["urls"] = json!(["https://other.invalid/blob"]);
        assert!(select_json(&doc).is_err());
        doc["layers"][0]["urls"] = json!([]);
        doc["layers"][0]["size"] = json!(MAX_BLOB + 1);
        assert!(select_json(&doc).is_err());
        let mut c = json!({"os":"linux","architecture":"amd64","rootfs":{"type":"layers",
            "diff_ids":[format!("sha256:{}", "b".repeat(64))]}});
        let p = Platform::parse("linux/amd64").unwrap();
        assert_eq!(config_diff_ids(&serde_json::to_vec(&c).unwrap(), &p, 1).unwrap().len(),1);
        assert!(config_diff_ids(&serde_json::to_vec(&c).unwrap(), &p, 2).is_err());
        c["architecture"] = json!("arm64");
        assert!(config_diff_ids(&serde_json::to_vec(&c).unwrap(), &p, 1).is_err());
    }

    #[test]
    fn duplicate_fields_rejected() {
        assert!(select(br#"{"schemaVersion":2,"schemaVersion":2,"mediaType":"x"}"#,
            &Platform::parse("linux/amd64").unwrap()).is_err());
    }
}
