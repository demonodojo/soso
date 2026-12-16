//! Compose verified TAR records without resolving any archive path on the host.
//! File identities survive deletion or replacement of a hard link's original name.
use crate::oci_tar::{Entry, Kind, MAX_ENTRIES, normalize};
use alloc::{collections::BTreeMap, format, string::String, vec::Vec};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Node {
    Directory,
    File(usize),
    Symlink(String),
}

#[derive(Default)]
pub struct Tree {
    nodes: BTreeMap<String, Node>,
    count: usize,
    bytes: usize,
}

impl Tree {
    pub fn entries(&self) -> impl Iterator<Item = (&String, &Node)> {
        self.nodes.iter()
    }

    fn remove(&mut self, path: &str) {
        if path.is_empty() { self.nodes.clear(); return; }
        self.nodes.remove(path);
        let prefix = format!("{path}/");
        let keys: Vec<_> = self.nodes.range(prefix.clone()..)
            .take_while(|(k, _)| k.starts_with(&prefix)).map(|(k, _)| k.clone()).collect();
        for key in keys { self.nodes.remove(&key); }
    }

    fn put(&mut self, path: &str, node: Node) -> Result<(), String> {
        self.bytes += path.len() + match &node { Node::Symlink(t) => t.len(), _ => 0 };
        if self.bytes > 16 * 1024 * 1024 || self.nodes.len() >= MAX_ENTRIES {
            return Err("OCI aggregate tree limit".into());
        }
        if self.nodes.contains_key(path) && node != Node::Directory { self.remove(path); }
        self.nodes.insert(path.into(), node);
        Ok(())
    }

    // Only the TAR parser supplies entries. Discard the whole tree on any error.
    pub fn apply(&mut self, entries: &[Entry], mut save: impl FnMut(&Entry, usize) -> Result<(), String>) -> Result<(), String> {
        if entries.len() > MAX_ENTRIES - self.count { return Err("too many OCI records".into()); }
        for e in entries {
            match &e.kind {
                Kind::Whiteout(p) | Kind::OpaqueDirectory(p) => self.remove(p),
                _ => {}
            }
        }
        for e in entries {
            self.count += 1;
            let path = e.path.as_str();
            if path.is_empty() && e.kind == Kind::Directory { continue; }
            if path.is_empty() || path.len() > 256 || normalize(path)? != path
                || path.split('/').any(|p| p == "@v12") {
                return Err("unsupported image path".into());
            }
            for (i, _) in path.match_indices('/') {
                let parent = &path[..i];
                match self.nodes.get(parent) {
                    None => self.put(parent, Node::Directory)?,
                    Some(Node::Directory) => {}
                    _ => return Err("non-directory parent in OCI image".into()),
                }
            }
            let node = match &e.kind {
                Kind::Whiteout(_) | Kind::OpaqueDirectory(_) => continue,
                Kind::Directory => Node::Directory,
                Kind::File => {
                    save(e, self.count)?;
                    Node::File(self.count)
                }
                Kind::Symlink(target) => Node::Symlink(target.clone()),
                Kind::Hardlink(target) => match self.nodes.get(target) {
                    Some(Node::File(id)) => Node::File(*id),
                    _ => return Err("unresolved or non-file OCI hard link".into()),
                },
            };
            self.put(path, node)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn entry(path: &str, kind: Kind) -> Entry {
        Entry { path: path.into(), kind, size: 0, mode: 0o644, uid: 0, gid: 0,
            mtime: "0".into(), atime: None, ctime: None, uname: None, gname: None }
    }

    #[test]
    fn lower_only_deletions_and_alias_identity() {
        let mut t = Tree::default();
        t.apply(&[entry("d/a", Kind::File), entry("alias", Kind::Hardlink("d/a".into())),
            entry("old", Kind::File)], |_, _| Ok(())).unwrap();
        t.apply(&[entry("d/new", Kind::File), entry("d/.wh..wh..opq", Kind::OpaqueDirectory("d".into())),
            entry("old", Kind::File), entry(".wh.old", Kind::Whiteout("old".into()))], |_, _| Ok(())).unwrap();
        assert_eq!(t.nodes["alias"], Node::File(1));
        assert_eq!(t.nodes["d/new"], Node::File(4));
        assert_eq!(t.nodes["old"], Node::File(6));
        assert!(!t.nodes.contains_key("d/a"));
    }

    #[test]
    fn never_write_through_link() {
        let mut t = Tree::default();
        t.apply(&[entry("bin", Kind::Symlink("usr/bin".into()))], |_, _| Ok(())).unwrap();
        assert!(t.apply(&[entry("bin/app", Kind::File)], |_, _| panic!()).is_err());
    }
}

#[derive(serde::Deserialize)]
struct ConfigFile { config: Runtime }

#[derive(serde::Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Runtime {
    entrypoint: Option<Vec<String>>,
    cmd: Option<Vec<String>>,
    env: Option<Vec<String>>,
    working_dir: Option<String>,
    user: Option<String>,
    volumes: Option<BTreeMap<String, serde_json::Value>>,
    healthcheck: Option<serde_json::Value>,
}

pub fn metadata(bytes: &[u8]) -> Result<String, String> {
    let c = serde_json::from_slice::<ConfigFile>(bytes).map_err(|_| "invalid OCI runtime config")?.config;
    if !matches!(c.user.as_deref(), None | Some("" | "0" | "root" | "0:0"))
        || c.volumes.is_some_and(|v| !v.is_empty()) || c.healthcheck.is_some() {
        return Err("unsupported image user, healthcheck or implicit volumes".into());
    }
    let mut argv = c.entrypoint.unwrap_or_default();
    let prefix = argv.len();
    argv.extend(c.cmd.unwrap_or_default());
    let mut m = crate::Manifiesto::nuevo("oci", crate::Base::Vacia);
    let mut args = argv.into_iter();
    m.comando = args.next().ok_or("image requires a default command")?;
    m.args = args.collect();
    if let Some(env) = c.env.filter(|env| !env.is_empty()) { m.env = env; }
    let cwd = c.working_dir.filter(|p| !p.is_empty()).unwrap_or_else(|| "/".into());
    if !crate::ruta_absoluta_simple(&cwd) || !crate::ruta_absoluta_simple(&m.comando)
        || m.comando == "/" || [&m.comando, &cwd].into_iter().chain(&m.args).chain(&m.env)
            .any(|v| v.contains(['\n', '\r', '\0']) || v.trim() != v)
        || m.env.iter().any(|e| !e.split_once('=').is_some_and(|(k, _)| !k.is_empty())) {
        return Err("unrepresentable OCI command, environment or working directory".into());
    }
    let text = format!("{}cwd={cwd}\nentrypoint_len={prefix}\n", m.a_texto());
    let decoded = crate::Manifiesto::parse(&text).map_err(|_| "invalid OCI defaults")?;
    if decoded.args != m.args || decoded.env != m.env || decoded.comando != m.comando {
        return Err("lossy OCI defaults".into());
    }
    Ok(text)
}

#[test]
fn config_is_data_not_manifest_directives() {
    let ok = metadata(br#"{"config":{"Cmd":["/bin/sh","-c","echo hi"],"WorkingDir":"/app"}}"#).unwrap();
    assert!(ok.contains("cwd=/app\n"));
    assert!(metadata(br#"{"config":{"Cmd":["/bin/sh"],"Env":["X=x\nred=propia"]}}"#).is_err());
    assert!(metadata(br#"{"config":{"Cmd":["/bin/sh"],"User":"123"}}"#).is_err());
}
