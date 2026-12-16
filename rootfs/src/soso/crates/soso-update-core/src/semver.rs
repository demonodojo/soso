//! Comparación semver numérica `major.minor.patch`.

use core::cmp::Ordering;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SemVer {
    pub major: u32,
    pub minor: u32,
    pub patch: u32,
}

/// Parsea `major.minor.patch` (ignora sufijos tras `-` o `+`).
pub fn parse(s: &str) -> Option<SemVer> {
    let base = s.split(['-', '+']).next()?.trim();
    let mut it = base.split('.');
    let major = it.next()?.parse().ok()?;
    let minor = it.next()?.parse().ok()?;
    let patch = it.next()?.parse().ok()?;
    Some(SemVer {
        major,
        minor,
        patch,
    })
}

pub fn cmp(a: &SemVer, b: &SemVer) -> Ordering {
    a.major
        .cmp(&b.major)
        .then_with(|| a.minor.cmp(&b.minor))
        .then_with(|| a.patch.cmp(&b.patch))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ordena() {
        let a = parse("0.2.0").unwrap();
        let b = parse("0.10.0").unwrap();
        assert_eq!(cmp(&a, &b), Ordering::Less);
        assert_eq!(cmp(&b, &a), Ordering::Greater);
        assert_eq!(cmp(&a, &parse("0.2.0").unwrap()), Ordering::Equal);
    }
}

/// Strict release versions for a persistent compatibility floor.
/// Unlike display/version discovery, reject suffixes and malformed versions.
pub fn parse_floor(s: &str) -> Option<SemVer> {
    let mut parts = s.split('.');
    fn component(s: &str) -> Option<u32> {
        if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit())
            || (s.len() > 1 && s.starts_with('0')) {
            return None;
        }
        s.parse().ok()
    }
    let version = SemVer {
        major: component(parts.next()?)?,
        minor: component(parts.next()?)?,
        patch: component(parts.next()?)?,
    };
    if parts.next().is_some() { return None; }
    Some(version)
}

/// Fail closed on an invalid floor or target. Both forward and rollback
/// candidates must be checked before arming a filesystem-changing update.
pub fn meets_floor(target: &str, floor: &str) -> bool {
    match (parse_floor(target), parse_floor(floor)) {
        (Some(target), Some(floor)) => cmp(&target, &floor) != Ordering::Less,
        _ => false,
    }
}

#[cfg(test)]
mod floor_tests {
    use super::*;
    #[test]
    fn rejects_downgrades_and_ambiguous_versions() {
        assert!(meets_floor("0.10.0", "0.9.9"));
        assert!(meets_floor("0.9.9", "0.9.9"));
        assert!(!meets_floor("0.9.8", "0.9.9"));
        for bad in ["", "0.9", "0.9.9.1", "0.09.9", "0.9.9-rc1", " 0.9.9", "0.9.+9", "4294967296.0.0"] {
            assert!(!meets_floor(bad, "0.9.9"));
            assert!(!meets_floor("0.9.9", bad));
        }
    }
}
