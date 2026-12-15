//! Native anonymous registry metadata fetch. No layers are downloaded and
//! no local image is installed by manifest inspect.
use super::*;
use socker_core::{image_ref::ImageRef, registry::{self, BearerChallenge}};
use soso_http::{FullResponse, TcpTransport, https_registry_get, registry_body};
use serde::Deserialize;
use sha2::{Digest, Sha256};

const MAX_MANIFEST: usize = 8 * 1024 * 1024;
const MAX_TOKEN: usize = 64 * 1024;

struct Net;

fn guest_wall_clock() -> Option<u64> {
    let mut ts = abi::Timespec::default();
    if sys::clock_gettime(abi::CLOCK_REALTIME, &mut ts) != 0 {
        return None;
    }
    let secs = u64::try_from(ts.tv_sec).ok()?;
    (secs >= 1_000_000_000).then_some(secs)
}

impl TcpTransport for Net {
    fn dns_resolve(&self, host: &str, out: &mut [u8; 4]) -> Result<(), i64> {
        sys::dns_resolve(host, out)
    }
    fn tcp_connect(&self, addr: abi::SockAddr, timeout_ms: u64) -> Result<u64, i64> {
        let fd = sys::tcp_connect(&addr, timeout_ms);
        if fd < 0 { Err(fd) } else { Ok(fd as u64) }
    }
    fn read_timeout(&self, fd: u64, buf: &mut [u8], timeout_ms: u64) -> i64 {
        sys::read_timeout(fd, buf, timeout_ms)
    }
    fn write_all(&self, fd: u64, data: &[u8]) -> Result<(), i64> {
        sys::write_all(fd, data)
    }
    fn close(&self, fd: u64) { let _ = sys::close(fd); }
}

fn get(url: &str, token: Option<&str>, accept: &str, limit: usize) -> Result<FullResponse, String> {
    // Limit wire bytes as well as decoded bytes; chunk framing has overhead.
    https_registry_get(&Net, url, token, accept, limit + 128 * 1024)
        .map_err(|_| "registry HTTPS request failed".into())
}

#[derive(Deserialize)]
struct TokenResponse {
    token: Option<String>,
    access_token: Option<String>,
}

fn token_from(response: FullResponse) -> Result<String, String> {
    if response.status != 200 {
        return Err(format!("token service HTTP {}", response.status));
    }
    let body = registry_body(response, MAX_TOKEN).map_err(|_| "invalid token response framing")?;
    let parsed: TokenResponse = serde_json::from_slice(&body).map_err(|_| "invalid token JSON")?;
    let token = match (parsed.token, parsed.access_token) {
        (Some(t), Some(a)) if t == a => t,
        (Some(t), None) | (None, Some(t)) => t,
        _ => return Err("missing or ambiguous registry token".into()),
    };
    if token.is_empty() || token.len() > 16384
        || !token.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~' | b'+' | b'/' | b'=')) {
        return Err("invalid registry token".into());
    }
    Ok(token)
}

fn authority(url: &str) -> Option<&str> {
    url.strip_prefix("https://")?.split('/').next()
}

fn anonymous_token(image: &ImageRef, url: &str, headers: &[(String, String)]) -> Result<String, String> {
    let mut challenges = headers.iter()
        .filter(|(k, v)| k.eq_ignore_ascii_case("www-authenticate")
            && v.split_whitespace().next().is_some_and(|s| s.eq_ignore_ascii_case("bearer")))
        .map(|(_, v)| v.as_str());
    let header = challenges.next().ok_or("registry requires unsupported authentication")?;
    if challenges.next().is_some() { return Err("ambiguous Bearer challenge".into()); }
    let challenge = BearerChallenge::parse(header)?;
    let token_url = challenge.anonymous_pull_url(image)?;
    // Do not turn a malicious registry response into an arbitrary
    // cross-origin request. Docker Hub has a known separate token host.
    if authority(&token_url) != authority(url)
        && !(image.registry == "docker.io" && authority(&token_url) == Some("auth.docker.io")) {
        return Err("untrusted cross-origin token service".into());
    }
    token_from(get(&token_url, None, "application/json", MAX_TOKEN)?)
}

fn fetch_manifest(image: &ImageRef) -> Result<Vec<u8>, String> {
    let url = registry::manifest_url(image)?;
    soso_http::set_wall_clock(guest_wall_clock);
    let mut response = get(&url, None, registry::MANIFEST_ACCEPT, MAX_MANIFEST)?;
    if response.status == 401 {
        let token = anonymous_token(image, &url, &response.headers)?;
        response = get(&url, Some(&token), registry::MANIFEST_ACCEPT, MAX_MANIFEST)?;
    }
    if response.status != 200 {
        return Err(format!("manifest request HTTP {}", response.status));
    }
    let mut digests = response.headers.iter()
        .filter(|(k, _)| k.eq_ignore_ascii_case("docker-content-digest"))
        .map(|(_, v)| v.as_str());
    let advertised = digests.next().map(String::from);
    if digests.next().is_some() { return Err("ambiguous manifest digest".into()); }
    let body = registry_body(response, MAX_MANIFEST).map_err(|_| "invalid manifest HTTP framing")?;
    let calculated = format!("sha256:{:x}", Sha256::digest(&body));
    if advertised.as_ref().is_some_and(|d| d != &calculated)
        || image.digest.as_ref().is_some_and(|d| d != &calculated) {
        return Err("manifest digest mismatch".into());
    }
    let json: serde_json::Value = serde_json::from_slice(&body).map_err(|_| "invalid manifest JSON")?;
    if json.get("schemaVersion").and_then(|v| v.as_u64()) != Some(2) {
        return Err("unsupported manifest schema".into());
    }
    Ok(body)
}

/// Blob redirects may use a signed CDN URL. Never send the registry token
/// to the CDN. Restrict cross-origin requests to known Docker Hub endpoints.
fn blob_redirect(image: &ImageRef, origin: &str, current: &str, location: &str) -> Result<String, String> {
    let next = if location.starts_with('/') && !location.starts_with("//") {
        format!("https://{}{location}", authority(current).ok_or("invalid redirect origin")?)
    } else {
        location.to_string()
    };
    let host = authority(&next).ok_or("blob redirect requires HTTPS")?;
    let hub_cdn = image.registry == "docker.io"
        && (matches!(host, "production.cloudflare.docker.com" | "production.cloudfront.docker.com")
            || (host.starts_with("docker-images-prod.") && host.ends_with(".r2.cloudflarestorage.com")));
    if Some(host) != authority(origin) && !hub_cdn {
        return Err("untrusted blob redirect origin".into());
    }
    Ok(next)
}

fn stream_blob(image: &ImageRef, digest: &str, size: u64,
    sink: &mut super::blob_cache::SegmentSink<'_>) -> Result<(), String> {
    let origin = registry::blob_url(image, digest)?;
    let mut url = origin.clone();
    let mut token: Option<String> = None;
    soso_http::set_wall_clock(guest_wall_clock);
    for _ in 0..8 {
        let same_origin = authority(&url) == authority(&origin);
        let auth = if same_origin { token.as_deref() } else { None };
        let (status, headers) = soso_http::https_registry_blob(&Net, &url, auth, size, sink)
            .map_err(|_| "registry blob HTTPS streaming failed")?;
        match status {
            200 => return Ok(()),
            401 if same_origin && token.is_none() => {
                token = Some(anonymous_token(image, &origin, &headers)?);
            }
            301 | 302 | 303 | 307 | 308 => {
                let mut locations = headers.iter().filter(|(k, _)| k.eq_ignore_ascii_case("location"));
                let (_, loc) = locations.next().ok_or("blob redirect missing location")?;
                if locations.next().is_some() { return Err("ambiguous blob redirect".into()); }
                url = blob_redirect(image, &origin, &url, loc)?;
            }
            _ => return Err(format!("blob request HTTP {status}")),
        }
    }
    Err("too many blob redirects or authentication attempts".into())
}

/// Native diagnostic command pending full manifest-driven pull.
pub fn fetch_blob(args: &[&str]) -> Result<u8, String> {
    let [reference, digest, size] = args else {
        return Err("uso: socker image fetch-blob IMAGE SHA256 SIZE".into());
    };
    let image = ImageRef::parse(reference)?;
    registry::blob_url(&image, digest)?;
    let size = size.parse::<u64>().map_err(|_| "invalid blob size")?;
    super::blob_cache::store(digest, size, |sink| stream_blob(&image, digest, size, sink))?;
    println!("{digest}");
    Ok(0)
}

/// Fetch only the manifest-selected configuration and compressed blobs.
/// The image is NOT installed or runnable until staged layer extraction
/// and verified publication are implemented.
pub fn fetch_layers(args: &[&str]) -> Result<u8, String> {
    use core_::oci_manifest::{self, Platform, Selection};
    let (reference, platform) = match args {
        [reference] => (*reference, "linux/amd64"),
        ["--platform", platform, reference] => (*reference, *platform),
        _ => return Err("uso: socker image fetch-layers [--platform PLATFORM] IMAGE".into()),
    };
    let platform = Platform::parse(platform)?;
    let image = ImageRef::parse(reference)?;
    let root = fetch_manifest(&image)?;
    let plan = match oci_manifest::select(&root, &platform)? {
        Selection::Image(plan) => plan,
        Selection::Child(desc) => {
            let mut child = image.clone();
            child.tag = None;
            child.digest = Some(desc.digest.clone());
            let bytes = fetch_manifest(&child)?;
            if bytes.len() as u64 != desc.size {
                return Err("child manifest size mismatch".into());
            }
            // Digest is checked inside fetch_manifest using the pinned ref.
            match oci_manifest::select(&bytes, &platform)? {
                Selection::Image(plan) => plan,
                Selection::Child(_) => return Err("nested image index not supported".into()),
            }
        }
    };
    let config = &plan.config;
    super::blob_cache::store(&config.digest, config.size, |sink| {
        stream_blob(&image, &config.digest, config.size, sink)
    })?;
    let config_bytes = super::blob_cache::read_metadata(&config.digest, config.size)?;
    let _diff_ids = oci_manifest::config_diff_ids(&config_bytes, &platform, plan.layers.len())?;
    for layer in &plan.layers {
        super::blob_cache::store(&layer.digest, layer.size, |sink| {
            stream_blob(&image, &layer.digest, layer.size, sink)
        })?;
    }
    println!("verified {} compressed layers for {}/{} (not installed)",
        plan.layers.len(), platform.os, platform.architecture);
    Ok(0)
}

pub fn command(args: &[&str]) -> Result<u8, String> {
    let ["inspect", reference] = args else {
        return Err("uso: socker manifest inspect IMAGE".into());
    };
    let image = ImageRef::parse(reference)?;
    let body = fetch_manifest(&image)?;
    sys::write_all(1, &body).map_err(|e| format!("manifest stdout: {}", errno_str(e)))?;
    sys::write_all(1, b"\n").map_err(|e| format!("manifest stdout: {}", errno_str(e)))?;
    Ok(0)
}
