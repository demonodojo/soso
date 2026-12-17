//! OCI Distribution registry request planning. No I/O and no credentials
//! in URLs. A caller must use verified TLS and handle redirects explicitly.
use alloc::{format, string::{String, ToString}, vec::Vec};
use crate::image_ref::ImageRef;

pub const MANIFEST_ACCEPT: &str = "application/vnd.oci.image.manifest.v1+json, application/vnd.oci.image.index.v1+json, application/vnd.docker.distribution.manifest.v2+json, application/vnd.docker.distribution.manifest.list.v2+json";

fn checked_ref(r: &ImageRef) -> Result<(), String> {
    if ImageRef::parse(&r.canonical())? != *r {
        return Err("noncanonical image reference".into());
    }
    Ok(())
}

pub fn manifest_url(r: &ImageRef) -> Result<String, String> {
    checked_ref(r)?;
    let host = if r.registry == "docker.io" { "registry-1.docker.io" } else { &r.registry };
    let selector = r.digest.as_deref().or(r.tag.as_deref()).ok_or("missing manifest selector")?;
    Ok(format!("https://{host}/v2/{}/manifests/{selector}", r.repository))
}

pub fn blob_url(r: &ImageRef, digest: &str) -> Result<String, String> {
    checked_ref(r)?;
    let hex = digest.strip_prefix("sha256:").ok_or("unsupported blob digest")?;
    if hex.len() != 64 || !hex.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) {
        return Err("invalid blob digest".into());
    }
    let host = if r.registry == "docker.io" { "registry-1.docker.io" } else { &r.registry };
    Ok(format!("https://{host}/v2/{}/blobs/{digest}", r.repository))
}

// Match the HTTPS authority used by soso-http: DNS/IPv4, optional port,
// default 443. Reject ambiguous authorities before comparing origins.
fn https_origin(url: &str) -> Option<(&str, u16)> {
    let rest = url.strip_prefix("https://")?;
    let authority = rest.split('/').next()?;
    let (host, port) = match authority.split_once(':') {
        Some((host, port)) => (host, port.parse::<u16>().ok()?),
        None => (authority, 443),
    };
    if port == 0 || host.len() > 253 || host.split('.').any(|p| p.is_empty()
        || p.len() > 63 || p.starts_with('-') || p.ends_with('-')
        || !p.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')) {
        return None;
    }
    Some((host, port))
}

pub fn same_https_origin(a: &str, b: &str) -> bool {
    match (https_origin(a), https_origin(b)) {
        (Some((ah, ap)), Some((bh, bp))) => ap == bp && ah.eq_ignore_ascii_case(bh),
        _ => false,
    }
}

/// Resolve HTTPS blob redirects without delegating registry credentials.
/// Allow only the original origin or the Docker Hub CDN endpoints.
pub fn blob_redirect(image: &ImageRef, origin: &str, current: &str, location: &str) -> Result<String, String> {
    if location.is_empty() || location.bytes().any(|b| b <= 32 || b >= 127 || b == b'#' || b == b'\\') {
        return Err("invalid blob redirect location".into());
    }
    let next = if location.starts_with("//") {
        format!("https:{location}")
    } else if location.starts_with('/') {
        let authority = current.strip_prefix("https://").and_then(|u| u.split('/').next())
            .ok_or("invalid redirect origin")?;
        format!("https://{authority}{location}")
    } else {
        location.to_string()
    };
    let (host, port) = https_origin(&next).ok_or("blob redirect requires a valid HTTPS origin")?;
    let canonical = host.to_ascii_lowercase();
    let hub_cdn = image.registry == "docker.io" && port == 443
        && (matches!(canonical.as_str(), "production.cloudflare.docker.com" | "production.cloudfront.docker.com")
            || canonical == "docker-images-prod.6aa30f8b08e16409b46e0173d6de2f56.r2.cloudflarestorage.com"
            // Docker Hub's production S3 bucket (bucket names are global).
            // The blob digest is verified regardless of the serving origin.
            || matches!(canonical.as_str(), "docker-images-prod.s3.dualstack.us-east-1.amazonaws.com"
                | "docker-images-prod.s3.us-east-1.amazonaws.com"));
    if !same_https_origin(&next, origin) && !hub_cdn {
        // Only a validated hostname and port; never log a signed query,
        // bearer token, path or arbitrary header content.
        return Err(format!("untrusted blob redirect origin: {host}:{port}"));
    }
    Ok(next)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BearerChallenge {
    realm: String,
    service: Option<String>,
    scope: Option<String>,
}

fn valid_realm(s: &str) -> bool {
    let Some(rest) = s.strip_prefix("https://") else { return false; };
    let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
    if authority.is_empty() || s.len() > 2048 || s.bytes().any(|b| b <= 32 || b >= 127)
        || s.contains(['?', '#', '\\', '@']) {
        return false;
    }
    // IPv4/DNS names and explicit ports only. Validate without interpreting
    // the authority as a Docker Hub short image name.
    let (host, port) = match authority.split_once(':') {
        Some((host, port)) => (host, Some(port)),
        None => (authority, None),
    };
    if host.len() > 253 || host.split('.').any(|p| p.is_empty() || p.len() > 63
        || p.starts_with('-') || p.ends_with('-')
        || !p.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')) {
        return false;
    }
    if port.is_some_and(|p| p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit())
        || p.parse::<u16>().ok().filter(|n| *n > 0).is_none()) {
        return false;
    }
    !path.split('/').any(|p| p == "." || p == "..")
}

fn token_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'!' | b'#' | b'$' | b'%' | b'&' | b'\'' | b'*' | b'+' | b'-' | b'.' | b'^' | b'_' | b'\x60' | b'|' | b'~')
}

impl BearerChallenge {
    /// Parse one Bearer challenge, not a combined Basic/Bearer header.
    /// Reject duplicate parameters, controls, non-HTTPS realms and oversized
    /// inputs. Quoted commas and quoted-pair escapes are parsed correctly.
    pub fn parse(header: &str) -> Result<Self, String> {
        if header.len() > 8192 || !header.is_ascii()
            || header.bytes().any(|b| b < 32 && b != b'\t' || b == 127) {
            return Err("invalid authentication challenge".into());
        }
        let header = header.trim();
        let (scheme, mut rest) = header.split_once(char::is_whitespace).ok_or("missing auth parameters")?;
        if !scheme.eq_ignore_ascii_case("bearer") {
            return Err("unsupported authentication scheme".into());
        }
        let mut params: Vec<(String, String)> = Vec::new();
        loop {
            rest = rest.trim_start();
            let n = rest.bytes().take_while(|b| token_char(*b)).count();
            if n == 0 { return Err("invalid authentication parameter".into()); }
            let key = rest[..n].to_ascii_lowercase();
            rest = rest[n..].trim_start().strip_prefix('=').ok_or("missing auth parameter value")?.trim_start();
            let value;
            if let Some(quoted) = rest.strip_prefix('"') {
                let mut out = String::new();
                let mut chars = quoted.char_indices();
                let mut end = None;
                while let Some((i, ch)) = chars.next() {
                    match ch {
                        '"' => { end = Some(i + 1); break; }
                        '\\' => {
                            let (_, ch) = chars.next().ok_or("incomplete quoted escape")?;
                            out.push(ch);
                        }
                        _ => out.push(ch),
                    }
                }
                rest = &quoted[end.ok_or("unterminated quoted auth parameter")?..];
                value = out;
            } else {
                let n = rest.bytes().take_while(|b| token_char(*b)).count();
                if n == 0 { return Err("empty authentication parameter".into()); }
                value = rest[..n].to_string();
                rest = &rest[n..];
            }
            if value.len() > 2048 || value.bytes().any(|b| b < 32 || b == 127)
                || params.iter().any(|(k, _)| k == &key) || params.len() >= 32 {
                return Err("invalid or duplicate authentication parameter".into());
            }
            params.push((key, value));
            rest = rest.trim_start();
            if rest.is_empty() { break; }
            rest = rest.strip_prefix(',').ok_or("invalid authentication separator")?;
        }
        let get = |key: &str| params.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone());
        let realm = get("realm").ok_or("Bearer challenge has no realm")?;
        if !valid_realm(&realm) { return Err("unsafe token service realm".into()); }
        Ok(Self { realm, service: get("service"), scope: get("scope") })
    }

    /// The caller requests only pull access to the selected repository.
    /// Never adopt a challenge-supplied push scope or a different repository.
    /// This URL is for anonymous token requests; credential delegation needs
    /// a separate explicit trust policy.
    pub fn anonymous_pull_url(&self, image: &ImageRef) -> Result<String, String> {
        checked_ref(image)?;
        let scope = format!("repository:{}:pull", image.repository);
        if self.scope.as_ref().is_some_and(|s| !s.is_empty() && s != &scope) {
            return Err("unexpected registry authorization scope".into());
        }
        let mut url = self.realm.clone();
        if !url.contains("://") { return Err("invalid realm".into()); }
        if !url[8..].contains('/') { url.push('/'); }
        url.push('?');
        if let Some(service) = &self.service {
            url.push_str("service=");
            url.push_str(&query_escape(service));
            url.push('&');
        }
        url.push_str("scope=");
        url.push_str(&query_escape(&scope));
        Ok(url)
    }
}

fn query_escape(s: &str) -> String {
    use core::fmt::Write;
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn distribution_endpoints() {
        let r = ImageRef::parse("alpine:3.22").unwrap();
        assert_eq!(manifest_url(&r).unwrap(), "https://registry-1.docker.io/v2/library/alpine/manifests/3.22");
        let d = format!("sha256:{}", "a".repeat(64));
        assert_eq!(blob_url(&r, &d).unwrap(), format!("https://registry-1.docker.io/v2/library/alpine/blobs/{d}"));
        assert!(blob_url(&r, "../secret").is_err());
        let r = ImageRef::parse("localhost:5000/team/app:RC_1").unwrap();
        assert_eq!(manifest_url(&r).unwrap(), "https://localhost:5000/v2/team/app/manifests/RC_1");
        let r = ImageRef::parse(&format!("alpine:3.22@{d}")).unwrap();
        assert!(manifest_url(&r).unwrap().ends_with(&d));
    }

    #[test]
    fn blob_redirect_origin_policy() {
        let hub = ImageRef::parse("alpine").unwrap();
        let origin = "https://registry-1.docker.io/v2/library/alpine/blobs/d";
        for url in [
            "https://production.cloudfront.docker.com/blob?signature=secret",
            "https://PRODUCTION.CLOUDFRONT.DOCKER.COM:443/blob",
            "//production.cloudfront.docker.com/blob",
            "https://production.cloudflare.docker.com/blob",
            "https://docker-images-prod.6aa30f8b08e16409b46e0173d6de2f56.r2.cloudflarestorage.com/blob",
            "https://docker-images-prod.s3.dualstack.us-east-1.amazonaws.com/blob?X-Amz-Signature=secret",
            "/other/blob",
            "https://registry-1.docker.io:443/blob",
        ] {
            assert!(blob_redirect(&hub, origin, origin, url).is_ok(), "{url}");
        }
        for url in [
            "http://production.cloudfront.docker.com/blob",
            "https://production.cloudfront.docker.com:8443/blob",
            "https://production.cloudfront.docker.com.evil.example/blob",
            "https://production.cloudfront.docker.com@evil.example/blob",
            "//127.0.0.1/blob",
            "https://docker-images-prod.attacker.r2.cloudflarestorage.com/blob",
            "https://docker-images-prod-evil.s3.dualstack.us-east-1.amazonaws.com/blob",
            "https://evil.s3.dualstack.us-east-1.amazonaws.com/blob",
            "https://evil.example/blob?signature=secret",
            "https://production.cloudfront.docker.com/blob#fragment",
        ] {
            let error = blob_redirect(&hub, origin, origin, url).unwrap_err();
            assert!(!error.contains("signature") && !error.contains("secret"), "{error}");
        }
        assert!(same_https_origin(origin, "https://REGISTRY-1.DOCKER.IO:443/blob"));
        assert!(!same_https_origin(origin, "https://registry-1.docker.io:444/blob"));
        assert!(!same_https_origin(origin, "https://production.cloudfront.docker.com/blob"));
        let private = ImageRef::parse("registry.example:5000/team/app").unwrap();
        let private_origin = "https://registry.example:5000/blob";
        assert!(blob_redirect(&private, private_origin, private_origin, "/next").is_ok());
        assert!(blob_redirect(&private, private_origin, private_origin,
            "https://production.cloudfront.docker.com/blob").is_err());
    }

    #[test]
    fn docker_hub_challenge() {
        let r = ImageRef::parse("alpine").unwrap();
        let c = BearerChallenge::parse(r#"Bearer realm="https://auth.docker.io/token",service="registry.docker.io",scope="repository:library/alpine:pull""#).unwrap();
        assert_eq!(c.anonymous_pull_url(&r).unwrap(), "https://auth.docker.io/token?service=registry.docker.io&scope=repository%3Alibrary%2Falpine%3Apull");
        let c = BearerChallenge::parse(r#"bearer realm="https://auth.example:8443/token", service="a,b&c""#).unwrap();
        assert!(c.anonymous_pull_url(&r).unwrap().contains("service=a%2Cb%26c&"));
        for scope in ["repository:other:pull", "repository:library/alpine:pull,push"] {
            let c = BearerChallenge::parse(&format!("Bearer realm=\"https://auth.example/token\",scope=\"{scope}\"")).unwrap();
            assert!(c.anonymous_pull_url(&r).is_err());
        }
    }

    #[test]
    fn reject_unsafe_challenges() {
        for h in [
            r#"Basic realm="https://auth.example/token""#,
            r#"Bearer realm="http://auth.example/token""#,
            r#"Bearer realm="https://user@auth.example/token""#,
            r#"Bearer realm="https://auth.example/token?scope=admin""#,
            r#"Bearer realm="https://auth.example:0/token""#,
            r#"Bearer realm="https://auth.example/token", realm="https://other.example/token""#,
            r#"Bearer realm="https://auth.example/token"#,
            "Bearer realm=\"https://auth.example/token\"\r\nX: y",
        ] {
            assert!(BearerChallenge::parse(h).is_err(), "{h}");
        }
    }
}
