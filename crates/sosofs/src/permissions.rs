//! Discretionary access policy shared by offline tests and future VFS callers.
//! A numeric UID (including zero) never grants an implicit bypass.
pub use crate::layout::InodePermissions;

#[derive(Clone, Copy, Debug)]
pub struct Identity<'a> {
    pub uid: u32,
    pub gid: u32,
    pub groups: &'a [u32],
}
impl Identity<'_> {
    fn in_group(self, gid: u32) -> bool { self.gid == gid || self.groups.contains(&gid) }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Access(u8);
impl Access {
    pub const READ: Self = Self(4);
    pub const WRITE: Self = Self(2);
    pub const EXECUTE: Self = Self(1);
    pub const SEARCH: Self = Self(1);
    pub const CHANGE_DIRECTORY: Self = Self(3);
    pub const LIST_DIRECTORY: Self = Self(5);
    pub const fn union(self, other: Self) -> Self { Self(self.0 | other.0) }
}

/// POSIX owner/group/other classes are exclusive, not additive. No ambient
/// administrator bypass: privileged maintenance is a distinct trusted path.
pub fn permits(id: Identity<'_>, inode: InodePermissions, access: Access) -> bool {
    if inode.mode & !0o7777 != 0 || inode.uid == u32::MAX || inode.gid == u32::MAX
        || id.uid == u32::MAX || id.gid == u32::MAX { return false; }
    let shift = if id.uid == inode.uid { 6 } else if id.in_group(inode.gid) { 3 } else { 0 };
    ((inode.mode >> shift) as u8 & access.0) == access.0
}

/// Removing or renaming a name requires write+search in its parent; sticky
/// directories additionally require ownership of parent or victim.
pub fn permits_remove(id: Identity<'_>, parent: InodePermissions, victim: InodePermissions) -> bool {
    permits(id, parent, Access::CHANGE_DIRECTORY)
        && (parent.mode & 0o1000 == 0 || id.uid == parent.uid || id.uid == victim.uid)
}

/// chmod cannot change owner or group or grant set-ID semantics. Until
/// setgid inheritance is implemented reject both set-ID mode bits.
pub fn permits_chmod(id: Identity<'_>, old: InodePermissions, mode: u16) -> bool {
    id.uid == old.uid && id.uid != u32::MAX && mode & !0o1777 == 0
}

/// Ownership of a new inode derives from authenticated credentials, never
/// from a caller-selected UID. No set-ID bits or sticky bit on regular files.
pub fn creation_permissions(id: Identity<'_>, parent: InodePermissions,
    requested: u16, umask: u16, directory: bool) -> Option<InodePermissions> {
    if !permits(id, parent, Access::CHANGE_DIRECTORY) || requested & !0o777 != 0
        || umask & !0o777 != 0 || parent.mode & 0o2000 != 0 { return None; }
    let mode = requested & !umask;
    let mode = if directory { mode } else { mode & 0o666 };
    Some(InodePermissions { uid: id.uid, gid: id.gid, mode })
}


use crate::{FsError, Sosofs};
use crate::layout::{FT_DIR, FT_FILE, FT_SYMLINK, ROOT_INODE, NAME_MAX};
use block_dev::BlockDevice;
use alloc::{vec::Vec, string::String};

/// One consistent regular-file image for the narrowly scoped native OTA
/// writer. No inode number or raw filesystem handle escapes the borrow.
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct OtaFileStat {
    pub size: u64,
    pub permissions: InodePermissions,
    pub mtime: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OtaFileImage {
    pub data:Vec<u8>,
    pub permissions:InodePermissions,
    pub mtime:u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthorizationError { Denied, InvalidPath, Filesystem(FsError) }
impl From<FsError> for AuthorizationError {
    fn from(e: FsError) -> Self { Self::Filesystem(e) }
}
type Result<T> = core::result::Result<T, AuthorizationError>;

/// Permission-checked view of v12, with an exclusive filesystem borrow.
/// No raw inode handles escape; every operation resolves and checks under
/// the same borrow. Follow symlinks within this filesystem only, checking
/// every traversed directory, including dot components. Never ascend above root.
/// Trusted caller supplies authenticated identity, never from a path.
/// Opaque mount-local root capability. Only trusted setup code may obtain
/// one; never deserialize a root inode from a userspace argument.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NamespaceRoot { ino: u64, read_only: bool, quota_bytes: u64 }
impl NamespaceRoot {
    pub fn read_only(self) -> bool { self.read_only }
    /// Trusted mount configuration only. Zero means unlimited. The token
    /// stays kernel-owned and is carried into inherited descriptor leases.
    pub(crate) fn with_quota(mut self, bytes: u64) -> Self {
        self.quota_bytes = bytes;
        self
    }
}

/// A root reservation has a role distinct from the descriptor RO bit.
/// Ordinary namespaces (including RO namespaces) remain exclusive.
/// Only explicitly admitted immutable image lowers may share exactly
/// the same root inode. Ancestors/descendants always conflict.
/// Independent ceilings for a shared data root, not a per-container charge.
/// All fields are explicit (zero is a real ceiling). This policy is
/// mount-local until the persistent volume registry is implemented.
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct SharedVolumeLimits {
    pub logical_bytes:u64,
    pub data_blocks:u64,
    pub metadata_items:u64,
}

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct RootReservation {root:NamespaceRoot, shared_lower:bool, shared_volume:bool, shared_limits:Option<SharedVolumeLimits>}
impl RootReservation {
    pub fn exclusive(root:NamespaceRoot)->Self {Self{root,shared_lower:false,shared_volume:false,shared_limits:None}}
    pub fn shared_lower(root:NamespaceRoot)->Result<Self> {
        if !root.read_only || root.quota_bytes!=0 {return Err(AuthorizationError::Denied);}
        Ok(Self{root,shared_lower:true,shared_volume:false,shared_limits:None})
    }
    pub fn shared_volume(root:NamespaceRoot)->Result<Self> {
        Self::shared_volume_with_limits(root,None)
    }
    fn shared_volume_with_limits(root:NamespaceRoot,shared_limits:Option<SharedVolumeLimits>)->Result<Self> {
        if root.quota_bytes!=0 {return Err(AuthorizationError::Denied);}
        Ok(Self{root,shared_lower:false,shared_volume:true,shared_limits})
    }
    pub fn root(self)->NamespaceRoot {self.root}
    pub fn is_shared_lower(self)->bool {self.shared_lower}
}

/// Prepared overlay topology, owned by trusted admission code. Does not
/// itself reserve the roots or authorize future writes to image layers.
#[derive(Clone,Debug,PartialEq,Eq)]
pub struct OverlayRoots {
    upper:NamespaceRoot,
    lowers:Vec<NamespaceRoot>,
    canonical_upper:String,
    canonical_lowers:Vec<String>,
    shared_volume:bool,
    shared_limits:Option<SharedVolumeLimits>,
    /// The root is one regular file, always read-only (Compose configs).
    file:bool,
}
impl OverlayRoots {
    /// Trusted admission only; does not grant writes or publish a policy.
    /// Both RO and RW leases must agree on the same physical root policy.
    pub fn with_shared_volume_limits(mut self,limits:SharedVolumeLimits)->Result<Self> {
        if !self.shared_volume || self.upper.quota_bytes!=0 || !self.lowers.is_empty() {
            return Err(AuthorizationError::Denied);
        }
        self.shared_limits=Some(limits);
        Ok(self)
    }
    pub fn upper(&self)->NamespaceRoot {self.upper}
    pub fn lowers(&self)->&[NamespaceRoot] {&self.lowers}
    pub fn canonical_upper(&self)->&str {&self.canonical_upper}
    pub fn canonical_lowers(&self)->&[String] {&self.canonical_lowers}
    pub fn reservations(&self)->Result<Vec<RootReservation>> {
        let mut out=Vec::new();
        out.try_reserve_exact(self.lowers.len()+1).map_err(|_|FsError::NoSpace)?;
        if self.shared_volume {out.push(RootReservation::shared_volume_with_limits(self.upper,self.shared_limits)?);}
        else if self.upper.read_only {out.push(RootReservation::shared_lower(self.upper)?);}
        else {out.push(RootReservation::exclusive(self.upper));}
        for &lower in &self.lowers {out.push(RootReservation::shared_lower(lower)?);}
        Ok(out)
    }
}

/// Prepared multi-mount routing table. The caller must resolve and authorize
/// each virtual component (including symlinks) before using route().
/// This type alone does not publish mounts or grant descriptor authority.
#[derive(Clone,Debug,PartialEq,Eq)]
pub struct OverlayMountTable {
    mounts:Vec<(String,OverlayRoots)>,
    // Once divided, this budget is a property of the whole prepared table.
    // A later writable mount must not acquire an uncharged root.
    partitioned_logical_limit:Option<u64>,
    physical_data_limit:Option<u64>,
    metadata_item_limit:Option<u64>,
    metadata_leaf_limit:Option<u64>,
    transaction_block_limit:Option<u64>,
}
impl OverlayMountTable {
    pub fn new(root:OverlayRoots)->Self {
        Self{mounts:alloc::vec![(String::from("/"),root)],partitioned_logical_limit:None,physical_data_limit:None,metadata_item_limit:None,metadata_leaf_limit:None,transaction_block_limit:None}
    }
    pub fn root(&self)->&OverlayRoots {&self.mounts[0].1}
    /// Limit committed data blocks across exclusive writable roots.
    /// This does not promise a bound on global B-tree/bitmap overhead.
    pub fn set_physical_data_limit(&mut self,blocks:u64)->Result<()> {
        if self.mounts.iter().any(|(_,t)|t.shared_volume && !t.upper.read_only) {
            return Err(AuthorizationError::Denied);
        }
        self.physical_data_limit=Some(blocks);
        Ok(())
    }
    /// Limit attributable committed metadata records, including whiteouts.
    /// This is a count of records, not a count of shared B-tree blocks.
    pub fn set_metadata_item_limit(&mut self,items:u64)->Result<()> {
        if self.mounts.iter().any(|(_,t)|t.shared_volume && !t.upper.read_only) {
            return Err(AuthorizationError::Denied);
        }
        self.metadata_item_limit=Some(items);
        Ok(())
    }
    /// Limit packed metadata leaf equivalents, not the physical placement
    /// of records in the shared tree. Both item and equivalent limits apply.
    pub fn set_metadata_leaf_limit(&mut self,blocks:u64)->Result<()> {
        if self.mounts.iter().any(|(_,t)|t.shared_volume && !t.upper.read_only) {
            return Err(AuthorizationError::Denied);
        }
        self.metadata_leaf_limit=Some(blocks);
        Ok(())
    }
    /// Cumulative CoW allocations allowed in one namespace mutation,
    /// including tree rewrites and the publication bitmap.
    pub fn set_transaction_block_limit(&mut self,blocks:u64) {
        self.transaction_block_limit=Some(blocks);
    }
    pub(crate) fn transaction_limit(&self)->Option<u64> {self.transaction_block_limit}
    fn has_storage_limits(&self)->bool {
        self.physical_data_limit.is_some() || self.metadata_item_limit.is_some() || self.metadata_leaf_limit.is_some()
    }
    fn has_enforced_limits(&self)->bool {
        self.has_storage_limits() || self.mounts.iter().any(|(_,t)|t.shared_limits.is_some())
    }
    fn check_usage(&self,usage:RootStorageUsage)->Result<()> {
        let items=usage.inode_items.checked_add(usage.dirent_items)
            .and_then(|n|n.checked_add(usage.extent_items)).ok_or(FsError::NoSpace)?;
        let leaves=usage.metadata_leaf_equivalents().ok_or(FsError::NoSpace)?;
        if self.physical_data_limit.is_some_and(|max|usage.data_blocks>max) ||
            self.metadata_item_limit.is_some_and(|max|items>max) ||
            self.metadata_leaf_limit.is_some_and(|max|leaves>max) {
            return Err(FsError::NoSpace.into());
        }
        Ok(())
    }
    /// Partition a finite logical namespace budget over exclusive writable
    /// roots. Unused shares are not borrowed: every existing descriptor
    /// retains a stable per-root ceiling, including after fork.
    /// Shared writable volumes are not charged, as on v11: the quota limits
    /// the container's own layer and a volume uses the space of the system.
    pub fn partition_logical_quota(&mut self,total:u64)->Result<()> {
        if total==0 {return Err(AuthorizationError::InvalidPath);}
        let count=self.mounts.iter().filter(|(_,t)|!t.upper.read_only && !t.shared_volume).count() as u64;
        if count==0 || total<count {return Err(FsError::NoSpace.into());}
        let share=total/count;
        let mut remainder=total%count;
        for (_,t) in &mut self.mounts {
            if !t.upper.read_only && !t.shared_volume {
                let extra=u64::from(remainder!=0);
                remainder-=extra;
                t.upper=t.upper.with_quota(share+extra);
            }
        }
        self.partitioned_logical_limit=Some(total);
        Ok(())
    }
    pub fn logical_quota(&self)->Result<Option<u64>> {
        let mut total=0u64;
        for (_,t) in &self.mounts {
            if t.upper.read_only || t.shared_volume {continue;}
            if t.upper.quota_bytes==0 {return Ok(None);}
            total=total.checked_add(t.upper.quota_bytes).ok_or(FsError::NoSpace)?;
        }
        Ok(Some(total))
    }
    pub fn mount_path<'a>(&'a self,path:&str)->Result<&'a str> {
        if !Self::valid_path(path){return Err(AuthorizationError::InvalidPath);}
        self.mounts.iter().filter(|(p,_)|p=="/" || path==p.as_str() ||
            path.strip_prefix(p.as_str()).is_some_and(|tail|tail.starts_with('/')))
            .max_by_key(|(p,_)|p.len()).map(|(p,_)|p.as_str()).ok_or(AuthorizationError::Denied)
    }
    fn valid_path(path:&str)->bool {
        path=="/" || path.starts_with('/') && path.len()<=4096 &&
            path[1..].split('/').all(|c|!c.is_empty() && c!="." && c!=".." &&
                c!=OVERLAY_WHITEOUT_DIR && c.len()<=NAME_MAX && !c.as_bytes().contains(&0))
    }
    pub fn add(&mut self,path:&str,topology:OverlayRoots)->Result<()> {
        if !Self::valid_path(path) || self.mounts.iter().any(|(p,_)|p==path) {
            return Err(AuthorizationError::InvalidPath);
        }
        // A finite partition is computed over the complete set of writable
        // roots. Adding another one, even with its own limit, would change
        // the sum and violate the advertised ceiling. Build a new candidate
        // if the writable topology needs to change; read-only additions
        // consume no share.
        if self.partitioned_logical_limit.is_some() && !topology.upper.read_only {
            return Err(AuthorizationError::Denied);
        }
        if self.has_storage_limits() && topology.shared_volume && !topology.upper.read_only {return Err(AuthorizationError::Denied);}
        self.mounts.try_reserve(1).map_err(|_|FsError::NoSpace)?;
        self.mounts.push((String::from(path),topology));
        Ok(())
    }
    /// Longest component-boundary match, not a string-prefix match.
    /// Returned path is relative to the selected overlay's virtual root.
    pub fn route<'a,'p>(&'a self,path:&'p str)->Result<(&'a OverlayRoots,&'p str)> {
        let prefix=self.mount_path(path)?;
        let (_,topology)=self.mounts.iter().find(|(p,_)|p.as_str()==prefix)
            .ok_or(AuthorizationError::Denied)?;
        let local=if prefix=="/" {path} else {&path[prefix.len()..]};
        Ok((topology,if local.is_empty(){"/"}else{local}))
    }
    /// Protect both exact mountpoints and their enclosing directories.
    pub(crate) fn protects_path(&self,path:&str)->bool {
        path=="/" || self.mounts.iter().any(|(mount,_)|
            mount==path || mount.strip_prefix(path).is_some_and(|tail|tail.starts_with('/')))
    }
    pub fn reservations(&self)->Result<Vec<RootReservation>> {
        let mut out=Vec::new();
        for (_,topology) in &self.mounts {
            let roots=topology.reservations()?;
            out.try_reserve(roots.len()).map_err(|_|FsError::NoSpace)?;
            out.extend(roots);
        }
        Ok(out)
    }
    pub(crate) fn revalidate<D:BlockDevice>(&self,fs:&mut Sosofs<D>,setup:Identity<'_>,
        external:&[RootReservation])->Result<bool> {
        // Recheck the invariant at the authority boundary, before any
        // reservation or descriptor is published.
        if let Some(total)=self.partitioned_logical_limit {
            if self.logical_quota()?!=Some(total) {return Err(AuthorizationError::Denied);}
        }
        let mut live=Vec::new();
        live.try_reserve(external.len()).map_err(|_|FsError::NoSpace)?;
        live.extend_from_slice(external);
        for (_,topology) in &self.mounts {
            if !revalidate_overlay_roots(fs,setup,topology,&live)? {return Ok(false);}
            let roots=topology.reservations()?;
            live.try_reserve(roots.len()).map_err(|_|FsError::NoSpace)?;
            live.extend(roots);
        }
        Ok(true)
    }
}

/// Verify that every namespace-visible reference to an inode stays under
/// the selected root. This is deliberately conservative: a shared hardlink
/// spanning roots is not a writable or readable namespace capability.
/// The parents come from the in-memory index kept by `parents.rs`.
fn check_scope_inode<D: BlockDevice>(fs: &mut Sosofs<D>, root: u64, ino: u64) -> Result<()> {
    if root==ROOT_INODE { return Ok(()); }
    let kind=fs.stat_inode(root)?.file_type;
    // A single-file root contains exactly itself.
    if kind==FT_FILE && ino==root { return Ok(()); }
    if kind!=FT_DIR { return Err(AuthorizationError::Denied); }
    if ino==root { return Ok(()); }
    let st=fs.stat_inode(ino)?;
    // Any doubt about the reverse references is a denial.
    let parents=|fs:&mut Sosofs<D>,child:u64| match fs.parents_of(child) {
        Ok(found) => Ok(found),
        Err(FsError::Io) => Err(AuthorizationError::from(FsError::Io)),
        _ => Err(AuthorizationError::Denied),
    };
    let references=parents(fs,ino)?;
    let expected=if st.file_type==FT_DIR {1} else {st.nlink() as usize};
    if references.is_empty() || references.len()!=expected {return Err(AuthorizationError::Denied);}
    let mut verified=alloc::collections::BTreeSet::new();
    verified.insert(root);
    for mut parent in references {
        let mut chain=alloc::collections::BTreeSet::new();
        while !verified.contains(&parent) {
            if parent==ROOT_INODE || !chain.insert(parent)
                || fs.stat_inode(parent)?.file_type!=FT_DIR {return Err(AuthorizationError::Denied);}
            let next=parents(fs,parent)?;
            if next.len()!=1 {return Err(AuthorizationError::Denied);}
            parent=next[0];
        }
        verified.extend(chain);
    }
    Ok(())
}

/// Walk actual directory ancestry to the volume root, independently of
/// caller DAC and path spelling. A malformed or incompletely scanned tree
/// is an error, never proof that two roots are disjoint.
fn directory_ancestors<D: BlockDevice>(fs: &mut Sosofs<D>, mut ino: u64) -> Result<Vec<u64>> {
    let mut chain = Vec::new();
    loop {
        if chain.contains(&ino)
            || fs.stat_inode(ino)?.file_type != FT_DIR {
            return Err(FsError::Corrupt.into());
        }
        chain.try_reserve(1).map_err(|_| FsError::NoSpace)?;
        chain.push(ino);
        if ino == ROOT_INODE { return Ok(chain); }
        ino = only_parent(fs, ino)?;
    }
}

fn only_parent<D: BlockDevice>(fs: &mut Sosofs<D>, ino: u64) -> Result<u64> {
    match fs.parents_of(ino)?[..] {
        [parent] => Ok(parent),
        _ => Err(FsError::Corrupt.into()),
    }
}

/// Ancestry of a mount root. A single-file root starts at the file, which
/// must have one name; everything above it is a directory as usual.
fn root_ancestors<D: BlockDevice>(fs: &mut Sosofs<D>, ino: u64) -> Result<Vec<u64>> {
    let st = fs.stat_inode(ino)?;
    if st.file_type != FT_FILE { return directory_ancestors(fs, ino); }
    if st.nlink() != 1 { return Err(FsError::Corrupt.into()); }
    let parent = only_parent(fs, ino)?;
    let mut chain = directory_ancestors(fs, parent)?;
    chain.try_reserve(1).map_err(|_| FsError::NoSpace)?;
    chain.insert(0, ino);
    Ok(chain)
}

/// Equal roots and ancestor/descendant roots conflict, regardless of
/// their RO flag, quota or spelling. Disjoint sibling trees are allowed.
pub(crate) fn roots_overlap<D: BlockDevice>(fs: &mut Sosofs<D>, a: NamespaceRoot,
    b: NamespaceRoot) -> Result<bool> {
    let aa = root_ancestors(fs, a.ino)?;
    if aa.contains(&b.ino) { return Ok(true); }
    let bb = root_ancestors(fs, b.ino)?;
    Ok(bb.contains(&a.ino))
}

/// This decision must be made under the same lock as publication of
/// live process reservations. Equal shared lowers are the only exception
/// to the preexisting overlap prohibition.
pub(crate) fn reservation_conflicts<D:BlockDevice>(fs:&mut Sosofs<D>,
    candidate:RootReservation, live:RootReservation)->Result<bool> {
    let overlaps=roots_overlap(fs,candidate.root,live.root)?;
    if !overlaps {return Ok(false);}
    if candidate.shared_volume && live.shared_volume && candidate.root.ino==live.root.ino {
        // A bounded volume cannot be reopened through an unlimited alias
        // or with a different ceiling while any live/retired lease pins it.
        return Ok(candidate.shared_limits!=live.shared_limits);
    }
    Ok(!(candidate.shared_lower && live.shared_lower && candidate.root==live.root))
}

pub(crate) fn prepare_overlay_roots<D:BlockDevice>(fs:&mut Sosofs<D>, setup:Identity<'_>,
    upper:&str, lowers:&[&str], quota:u64)->Result<OverlayRoots> {
    if lowers.is_empty() {return Err(AuthorizationError::InvalidPath);}
    prepare_mount_roots(fs,setup,upper,lowers,quota)
}

pub(crate) fn prepare_mount_roots<D:BlockDevice>(fs:&mut Sosofs<D>,setup:Identity<'_>,
    upper:&str,lowers:&[&str],quota:u64)->Result<OverlayRoots> {
    let (root,canonical_upper)=AuthorizedV12::namespace_root(fs,setup,upper,false)?;
    let upper=root.with_quota(quota);
    let mut lower_roots=Vec::new();
    let mut canonical_lowers=Vec::new();
    lower_roots.try_reserve_exact(lowers.len()).map_err(|_|FsError::NoSpace)?;
    canonical_lowers.try_reserve_exact(lowers.len()).map_err(|_|FsError::NoSpace)?;
    roots_overlap(fs,upper,upper)?;
    for path in lowers {
        let (root,canonical)=AuthorizedV12::namespace_root(fs,setup,path,true)?;
        if roots_overlap(fs,upper,root)? {return Err(AuthorizationError::Denied);}
        for &prior in &lower_roots {
            if roots_overlap(fs,prior,root)? {return Err(AuthorizationError::Denied);}
        }
        lower_roots.push(root);
        canonical_lowers.push(canonical);
    }
    Ok(OverlayRoots{upper,lowers:lower_roots,canonical_upper,canonical_lowers,shared_volume:false,shared_limits:None,file:false})
}

pub(crate) fn prepare_readonly_mount<D:BlockDevice>(fs:&mut Sosofs<D>,setup:Identity<'_>,path:&str)->Result<OverlayRoots> {
    let (upper,canonical_upper)=AuthorizedV12::namespace_root(fs,setup,path,true)?;
    Ok(OverlayRoots{upper,canonical_upper,lowers:Vec::new(),canonical_lowers:Vec::new(),shared_volume:false,shared_limits:None,file:false})
}

/// Live data mounts share only an identical physical root. The RO bit
/// belongs to the lease, not to the underlying data or image guards.
pub(crate) fn prepare_shared_volume<D:BlockDevice>(fs:&mut Sosofs<D>,setup:Identity<'_>,path:&str,ro:bool)->Result<OverlayRoots> {
    let (upper,canonical_upper)=AuthorizedV12::namespace_root(fs,setup,path,ro)?;
    let shared_limits=fs.shared_policy.as_ref().and_then(|policy|policy.entries().iter()
        .find(|entry|entry.root_inode==upper.ino).map(|entry|entry.limits));
    Ok(OverlayRoots{upper,canonical_upper,lowers:Vec::new(),canonical_lowers:Vec::new(),shared_volume:true,shared_limits,file:false})
}

/// One regular file, read-only for the namespace and live for the host. Its
/// only name is pinned while mounted, so ancestry stays unambiguous.
pub(crate) fn prepare_file_mount<D:BlockDevice>(fs:&mut Sosofs<D>,setup:Identity<'_>,path:&str)->Result<OverlayRoots> {
    let (dir,name)=path.rsplit_once('/').ok_or(AuthorizationError::InvalidPath)?;
    AuthorizedV12::<D>::component(name)?;
    let mut host=AuthorizedV12::new(fs,setup,0o077);
    let (_,parent)=host.directory_identity(if dir.is_empty() {"/"} else {dir})?;
    let canonical_upper=alloc::format!("{}/{name}",parent.trim_end_matches('/'));
    let (ino,st,_)=host.path_metadata(&canonical_upper,false)?;
    if st.file_type!=FT_FILE {return Err(FsError::NotAFile.into());}
    if st.nlink()!=1 {return Err(AuthorizationError::Denied);}
    Ok(OverlayRoots{upper:NamespaceRoot{ino,read_only:true,quota_bytes:0},canonical_upper,
        lowers:Vec::new(),canonical_lowers:Vec::new(),shared_volume:true,shared_limits:None,file:true})
}

pub(crate) fn revalidate_overlay_roots<D:BlockDevice>(fs:&mut Sosofs<D>, setup:Identity<'_>,
    prepared:&OverlayRoots, live:&[RootReservation])->Result<bool> {
    // All paths must still denote exactly the previously admitted root.
    // Revalidate aliases/canonical spelling and pairwise disjointness.
    let lower_names:Vec<&str>=prepared.canonical_lowers.iter().map(|s|s.as_str()).collect();
    let current=if prepared.file {
        prepare_file_mount(fs,setup,&prepared.canonical_upper)?
    }else if prepared.shared_volume {
        let volume=prepare_shared_volume(fs,setup,&prepared.canonical_upper,prepared.upper.read_only)?;
        // Restored policy is authoritative. A prepared candidate cannot
        // override it (including through a read-only alias).
        match (volume.shared_limits,prepared.shared_limits) {
            (Some(expected),requested) if requested!=Some(expected)=>return Err(AuthorizationError::Denied),
            (_,Some(limits))=>volume.with_shared_volume_limits(limits)?,
            (_,None)=>volume,
        }
    }else if prepared.upper.read_only {
        prepare_readonly_mount(fs,setup,&prepared.canonical_upper)?
    }else{prepare_mount_roots(fs,setup,&prepared.canonical_upper,&lower_names,
        prepared.upper.quota_bytes)?};
    if current.file!=prepared.file || current.shared_volume!=prepared.shared_volume || current.shared_limits!=prepared.shared_limits ||
        current.upper!=prepared.upper || current.lowers!=prepared.lowers
        || current.canonical_upper!=prepared.canonical_upper
        || current.canonical_lowers!=prepared.canonical_lowers {
        return Err(AuthorizationError::Denied);
    }
    for candidate in current.reservations()? {
        for &existing in live {
            if reservation_conflicts(fs,candidate,existing)? {return Ok(false);}
        }
    }
    Ok(true)
}

/// Install the complete set of currently live immutable lowers. The
/// trusted kernel supplies it under PROCS -> VOLUME, including all
/// descendants and lease holders. Build a replacement before changing
/// the existing guard, so failed admission never unpins live layers.
/// An external hardlink to a frozen inode is frozen as well.
pub(crate) fn install_image_guards<D:BlockDevice>(fs:&mut Sosofs<D>,
    reservations:&[RootReservation])->Result<()> {
    use crate::layout::{Key,KIND_DIRENT,DirentItem,ITEM_PAYLOAD};
    use zerocopy::FromBytes;
    if fs.dirty || fs.write_fenced {return Err(FsError::Io.into());}
    let mut roots=Vec::new();
    let mut frozen=Vec::new();
    let mut ancestors=Vec::new();
    let mut seen=alloc::collections::BTreeSet::new();
    let mut budget=catalog_item_budget(fs);
    for reservation in reservations {
        let root=reservation.root;
        // Pin exclusive upper roots as well, but do not freeze their
        // contents. All live reservations protect directory topology.
        let chain=root_ancestors(fs,root.ino)?;
        ancestors.try_reserve(chain.len()).map_err(|_|FsError::NoSpace)?;
        ancestors.extend(chain);
        if !reservation.shared_lower {continue;}
        if !root.read_only || root.quota_bytes!=0 {return Err(AuthorizationError::Denied);}
        if roots.contains(&root.ino) {continue;}
        roots.try_reserve(1).map_err(|_|FsError::NoSpace)?;
        roots.push(root.ino);
        let mut pending=alloc::vec![root.ino];
        while let Some(ino)=pending.pop() {
            if !seen.insert(ino) {continue;}
            if budget==0 {return Err(FsError::NoSpace.into());}
            budget-=1;
            frozen.try_reserve(1).map_err(|_|FsError::NoSpace)?;
            frozen.push(ino);
            let st=fs.stat_inode(ino)?;
            fs.inode_permissions(ino)?;
            match st.file_type {
                FT_FILE|FT_SYMLINK=>{},
                FT_DIR=>{
                    let (min,end)=Key::range(ino,KIND_DIRENT);
                    let mut rows:Vec<[u8;ITEM_PAYLOAD]>=Vec::new();
                    let mut failed=false;
                    fs.find_first(min,end,&mut |payload|{
                        if budget==0 || rows.try_reserve(1).is_err(){failed=true;return true;}
                        budget-=1;
                        rows.push(*payload);
                        false
                    })?;
                    if failed {return Err(FsError::NoSpace.into());}
                    pending.try_reserve(rows.len()).map_err(|_|FsError::NoSpace)?;
                    for row in rows {
                        let (entry,_)=DirentItem::read_from_prefix(&row).map_err(|_|FsError::Corrupt)?;
                        if entry.name_len==0 || usize::from(entry.name_len)>NAME_MAX {
                            return Err(FsError::Corrupt.into());
                        }
                        let name=core::str::from_utf8(entry.name_bytes()).map_err(|_|FsError::Corrupt)?;
                        AuthorizedV12::<D>::component(name)?;
                        if name==OVERLAY_WHITEOUT_DIR {return Err(AuthorizationError::Denied);}
                        pending.push(entry.child.get());
                    }
                },
                _=>return Err(FsError::Corrupt.into()),
            }
        }
    }
    frozen.sort_unstable();
    ancestors.sort_unstable();
    ancestors.dedup();
    fs.frozen_image_inodes=frozen;
    fs.pinned_image_ancestors=ancestors;
    Ok(())
}

const OVERLAY_WHITEOUT_DIR: &str = ".socker-ocultos";
/// Reserved in all authorized v12 paths, including symlink expansion.
/// Kept distinct from the legacy user-visible whiteout convention.
pub(crate) const V12_WHITEOUT_DIR: &str = ".soso-v12-whiteouts";
pub(crate) const WHITEOUT_PERMS: InodePermissions = InodePermissions {uid:0,gid:0,mode:0};

fn whiteout_directory<D: BlockDevice>(fs: &mut Sosofs<D>, scope: NamespaceRoot,
    dir: u64, upper: bool) -> Result<Option<u64>> {
    match fs.lookup(dir,OVERLAY_WHITEOUT_DIR) {
        Ok(_) => return Err(AuthorizationError::Denied),
        Err(FsError::NotFound) => {},
        Err(e) => return Err(e.into()),
    }
    let ino = match fs.lookup(dir,V12_WHITEOUT_DIR) {
        Ok(ino) => ino,
        Err(FsError::NotFound) => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    if !upper {return Err(AuthorizationError::Denied);}
    check_scope_inode(fs,scope.ino,ino)?;
    if fs.stat_inode(ino)?.file_type != FT_DIR || fs.inode_permissions(ino)? != WHITEOUT_PERMS {
        return Err(FsError::Corrupt.into());
    }
    Ok(Some(ino))
}

fn whiteout_present<D: BlockDevice>(fs:&mut Sosofs<D>, scope:NamespaceRoot,
    marker_dir:Option<u64>, name:&str) -> Result<bool> {
    let Some(dir)=marker_dir else {return Ok(false);};
    let ino=match fs.lookup(dir,name) {
        Ok(ino)=>ino,
        Err(FsError::NotFound)=>return Ok(false),
        Err(e)=>return Err(e.into()),
    };
    check_scope_inode(fs,scope.ino,ino)?;
    let st=fs.stat_inode(ino)?;
    if st.file_type!=FT_FILE || st.size.get()!=0 || st.nlink()!=1
        || fs.inode_permissions(ino)?!=WHITEOUT_PERMS {return Err(FsError::Corrupt.into());}
    Ok(true)
}

/// Bounded, component-by-component layer lookup foundation. The upper
/// wins; lowers are supplied bottom-to-top. A non-directory shadows
/// all lower directories of the same name. Errors other than a missing
/// dirent never fall through. Protected upper markers hide lower entries
/// and make a recreated upper directory opaque. Legacy whiteouts and
/// intermediate symlinks still fail closed.
fn overlay_resolve<D: BlockDevice>(fs: &mut Sosofs<D>, id: Identity<'_>,
    upper: NamespaceRoot, lowers: &[NamespaceRoot], path: &str)
    -> Result<Vec<(NamespaceRoot, u64, u8)>> {
    if (upper.read_only && !lowers.is_empty())
        || !path.starts_with('/') || path.len() > 4096 {
        return Err(AuthorizationError::InvalidPath);
    }
    let mut active = Vec::new();
    active.try_reserve_exact(lowers.len().checked_add(1).ok_or(FsError::NoSpace)?).map_err(|_| FsError::NoSpace)?;
    for scope in core::iter::once(upper).chain(lowers.iter().rev().copied()) {
        if scope != upper && !scope.read_only { return Err(AuthorizationError::Denied); }
        root_ancestors(fs, scope.ino)?;
        for &(other, _, _) in &active {
            if roots_overlap(fs, scope, other)? { return Err(AuthorizationError::Denied); }
        }
        let kind = fs.stat_inode(scope.ino)?.file_type;
        if kind != FT_DIR && (kind != FT_FILE || !upper.read_only || !lowers.is_empty()) {
            return Err(AuthorizationError::Denied);
        }
        active.push((scope, scope.ino, kind));
    }
    if path == "/" { return Ok(active); }
    let mut parts = path[1..].split('/').peekable();
    while let Some(name) = parts.next() {
        AuthorizedV12::<D>::component(name)?;
        if name == OVERLAY_WHITEOUT_DIR { return Err(AuthorizationError::Denied); }
        let mut next = Vec::new();
        next.try_reserve_exact(active.len()).map_err(|_| FsError::NoSpace)?;
        for (scope, dir, kind) in active {
            if kind != FT_DIR { return Err(FsError::NotADir.into()); }
            check_scope_inode(fs, scope.ino, dir)?;
            if !permits(id, fs.inode_permissions(dir)?, Access::SEARCH) {
                return Err(AuthorizationError::Denied);
            }
            let marker_dir=whiteout_directory(fs,scope,dir,scope==upper)?;
            let hidden=whiteout_present(fs,scope,marker_dir,name)?;
            let ino = match fs.lookup(dir, name) {
                Ok(ino) => ino,
                Err(FsError::NotFound) if hidden => break,
                Err(FsError::NotFound) => continue,
                Err(e) => return Err(e.into()),
            };
            let kind = fs.stat_inode(ino)?.file_type;
            if !matches!(kind, FT_DIR | FT_FILE | FT_SYMLINK) { return Err(FsError::Corrupt.into()); }
            if !next.is_empty() && kind != FT_DIR { break; }
            check_scope_inode(fs, scope.ino, ino)?;
            fs.inode_permissions(ino)?;
            next.push((scope, ino, kind));
            if kind != FT_DIR || hidden { break; }
        }
        if next.is_empty() { return Err(FsError::NotFound.into()); }
        if parts.peek().is_some() && next[0].2 != FT_DIR {
            return Err(FsError::NotADir.into());
        }
        active = next;
    }
    Ok(active)
}

/// Resolve symbolic links in the merged virtual namespace, never in the
/// physical layer that supplied the link. Retain the canonical virtual
/// name so a later layer operation cannot accidentally follow a different
/// target. A missing final component is allowed only for create/rename.
pub(crate) fn overlay_canonical<D:BlockDevice>(fs:&mut Sosofs<D>, id:Identity<'_>,
    upper:NamespaceRoot, lowers:&[NamespaceRoot], path:&str, follow_final:bool,
    allow_missing:bool) -> Result<String> {
    virtual_canonical(fs,id,path,follow_final,allow_missing,
        |fs,id,path|overlay_resolve(fs,id,upper,lowers,path))
}

pub(crate) fn mount_canonical<D:BlockDevice>(fs:&mut Sosofs<D>,id:Identity<'_>,
    table:&OverlayMountTable,path:&str,follow_final:bool,allow_missing:bool)->Result<String> {
    virtual_canonical(fs,id,path,follow_final,allow_missing,|fs,id,path|{
        let (topology,local)=table.route(path)?;
        // Crossing a mount requires a real directory (or, for a single
        // file, a real file) at the covered location, resolved in the
        // nearest enclosing mount.
        if path!="/" && local=="/" {
            let (prefix,covered)=table.mounts.iter().filter(|(p,_)|
                p.as_str()!=path && (p=="/" || path.strip_prefix(p.as_str()).is_some_and(|t|t.starts_with('/'))))
                .max_by_key(|(p,_)|p.len()).ok_or(AuthorizationError::Denied)?;
            let relative=if prefix=="/"{path}else{&path[prefix.len()..]};
            let rows=overlay_resolve(fs,id,covered.upper(),covered.lowers(),relative)?;
            for (_,ino,kind) in rows {
                if topology.file {
                    if kind!=FT_FILE {return Err(FsError::NotAFile.into());}
                    continue;
                }
                if kind!=FT_DIR {return Err(FsError::NotADir.into());}
                if !permits(id,fs.inode_permissions(ino)?,Access::SEARCH){return Err(AuthorizationError::Denied);}
            }
        }
        overlay_resolve(fs,id,topology.upper(),topology.lowers(),local)
    })
}

/// Namespace mutation endpoints must have literal final names.
pub(crate) fn mounted_directory_path_for_inode<D:BlockDevice>(fs:&mut Sosofs<D>,id:Identity<'_>,
    table:&OverlayMountTable,ino:u64,hint:&str)->Result<String> {
    // A lower can be shared by multiple mounts. The hint identifies
    // the mount, never grants authority to a replacement inode.
    let (topology,local)=table.route(hint)?;
    let relative=overlay_directory_path_for_inode(fs,id,topology,ino,local)?;
    let prefix=table.mount_path(hint)?;
    let path=if prefix=="/" {relative}
        else if relative=="/" {String::from(prefix)}
        else {alloc::format!("{prefix}{relative}")};
    let canonical=mount_canonical(fs,id,table,&path,true,false)?;
    let (selected,local)=table.route(&canonical)?;
    if canonical!=path || table.mount_path(&canonical)?!=prefix || selected!=topology {
        return Err(AuthorizationError::Denied);
    }
    let rows=overlay_resolve(fs,id,selected.upper(),selected.lowers(),local)?;
    if !rows.iter().any(|&(_,i,kind)|i==ino && kind==FT_DIR) {
        return Err(AuthorizationError::Denied);
    }
    Ok(path)
}

pub(crate) fn mounted_mutation_path<D:BlockDevice>(fs:&mut Sosofs<D>,id:Identity<'_>,
    table:&OverlayMountTable,path:&str,follow:bool,missing:bool)->Result<String> {
    AuthorizedV12::<D>::component(path.rsplit('/').next().ok_or(AuthorizationError::InvalidPath)?)?;
    let canonical=mount_canonical(fs,id,table,path,follow,missing)?;
    if table.protects_path(&canonical) {return Err(AuthorizationError::Denied);}
    Ok(canonical)
}

fn virtual_canonical<D:BlockDevice>(fs:&mut Sosofs<D>, id:Identity<'_>,
    path:&str, follow_final:bool, allow_missing:bool,
    mut lookup:impl FnMut(&mut Sosofs<D>,Identity<'_>,&str)->Result<Vec<(NamespaceRoot,u64,u8)>>) -> Result<String> {
    use alloc::collections::VecDeque;
    if !path.starts_with('/') || path.len()>4096 || path.as_bytes().contains(&0) {
        return Err(AuthorizationError::InvalidPath);
    }
    let mut pending:VecDeque<String>=path.split('/').filter(|s|!s.is_empty()).map(String::from).collect();
    if path.len()>1 && path.ends_with('/') {pending.push_back(String::from("."));}
    let mut names:Vec<String>=Vec::new();
    let mut links=0usize;
    // Validate roots even for the virtual root and an empty pending list.
    lookup(fs,id,"/")?;
    while let Some(name)=pending.pop_front() {
        let parent=alloc::format!("/{}",names.join("/"));
        let parents=lookup(fs,id,&parent)?;
        for (_,ino,kind) in parents {
            if kind!=FT_DIR {return Err(FsError::NotADir.into());}
            if !permits(id,fs.inode_permissions(ino)?,Access::SEARCH) {
                return Err(AuthorizationError::Denied);
            }
        }
        if name=="." {continue;}
        if name==".." {
            if names.pop().is_none() {return Err(AuthorizationError::InvalidPath);}
            continue;
        }
        AuthorizedV12::<D>::component(&name)?;
        if name==OVERLAY_WHITEOUT_DIR {return Err(AuthorizationError::Denied);}
        let candidate=if parent=="/" {alloc::format!("/{name}")}else{alloc::format!("{parent}/{name}")};
        if candidate.len()>4096 {return Err(AuthorizationError::InvalidPath);}
        let rows=match lookup(fs,id,&candidate) {
            Ok(rows)=>rows,
            Err(AuthorizationError::Filesystem(FsError::NotFound)) if allow_missing && pending.is_empty()=>{
                return Ok(candidate);
            },
            Err(e)=>return Err(e),
        };
        let (_,ino,kind)=rows[0];
        if kind==FT_SYMLINK && (follow_final || !pending.is_empty()) {
            links+=1;
            if links>40 {return Err(FsError::SymlinkLoop.into());}
            let target=fs.readlink(ino)?;
            if target.is_empty() || target.len()>4096 || target.as_bytes().contains(&0) {
                return Err(AuthorizationError::InvalidPath);
            }
            if target.starts_with('/') {names.clear();}
            if target.ends_with('/') {pending.push_front(String::from("."));}
            for part in target.split('/').rev().filter(|s|!s.is_empty()) {
                pending.push_front(String::from(part));
            }
            if pending.iter().map(|p|p.len()+1).sum::<usize>()>4096 {
                return Err(AuthorizationError::InvalidPath);
            }
        } else {
            if !pending.is_empty() && kind!=FT_DIR {return Err(FsError::NotADir.into());}
            names.push(name);
        }
    }
    let canonical=alloc::format!("/{}",names.join("/"));
    if canonical.len()>4096 {return Err(AuthorizationError::InvalidPath);}
    Ok(canonical)
}

/// Resolve and authorize the visible regular inode without re-resolving
/// its name in an individual physical layer. The caller must retain the
/// volume borrow. Only the descriptor registry/ELF snapshot use this.
fn overlay_file_target<D:BlockDevice>(fs:&mut Sosofs<D>, id:Identity<'_>,
    topology:&OverlayRoots,path:&str,follow_final:bool,access:Access)
    -> Result<(NamespaceRoot,u64)> {
    let path=overlay_canonical(fs,id,topology.upper(),topology.lowers(),path,follow_final,false)?;
    let rows=overlay_resolve(fs,id,topology.upper(),topology.lowers(),&path)?;
    let (scope,ino,kind)=rows[0];
    if kind==FT_SYMLINK {return Err(FsError::SymlinkLoop.into());}
    if kind!=FT_FILE {return Err(FsError::NotAFile.into());}
    check_scope_inode(fs,scope.ino,ino)?;
    if !permits(id,fs.inode_permissions(ino)?,access) {return Err(AuthorizationError::Denied);}
    Ok((scope,ino))
}

pub(crate) fn overlay_load_executable<D:BlockDevice>(fs:&mut Sosofs<D>,id:Identity<'_>,
    topology:&OverlayRoots,path:&str)->Result<Vec<u8>> {
    let (_,ino)=overlay_file_target(fs,id,topology,path,true,Access::READ.union(Access::EXECUTE))?;
    let size=usize::try_from(fs.stat_inode(ino)?.size.get()).map_err(|_|AuthorizationError::InvalidPath)?;
    if size==0 || size>16*1024*1024 {return Err(AuthorizationError::InvalidPath);}
    let mut bytes=Vec::new();
    bytes.try_reserve_exact(size).map_err(|_|FsError::NoSpace)?;
    bytes.resize(size,0);
    fs.read_file_range(ino,0,size,&mut bytes)?;
    Ok(bytes)
}

/// Metadata/access helpers for kernel routing. Keep all resolution in
/// the virtual namespace, and preserve the ordinary v12 DAC contract.
pub(crate) fn overlay_path_metadata<D:BlockDevice>(fs:&mut Sosofs<D>,id:Identity<'_>,
    topology:&OverlayRoots,path:&str,follow:bool)
    ->Result<(u64,crate::layout::InodeItem,InodePermissions)> {
    let path=overlay_canonical(fs,id,topology.upper(),topology.lowers(),path,follow,false)?;
    let rows=overlay_resolve(fs,id,topology.upper(),topology.lowers(),&path)?;
    let (scope,ino,_)=rows[0];
    check_scope_inode(fs,scope.ino,ino)?;
    let perms=fs.inode_permissions(ino)?;
    if !permits(id,perms,Access::READ){return Err(AuthorizationError::Denied);}
    Ok((ino,fs.stat_inode(ino)?,perms))
}
pub(crate) fn overlay_check_access<D:BlockDevice>(fs:&mut Sosofs<D>,id:Identity<'_>,
    topology:&OverlayRoots,path:&str,mode:u8)->Result<()> {
    if mode&!7!=0 {return Err(AuthorizationError::InvalidPath);}
    let path=overlay_canonical(fs,id,topology.upper(),topology.lowers(),path,true,false)?;
    let rows=overlay_resolve(fs,id,topology.upper(),topology.lowers(),&path)?;
    let (scope,ino,_)=rows[0];
    check_scope_inode(fs,scope.ino,ino)?;
    if !permits(id,fs.inode_permissions(ino)?,Access(mode)){return Err(AuthorizationError::Denied);}
    Ok(())
}
pub(crate) fn overlay_readlink<D:BlockDevice>(fs:&mut Sosofs<D>,id:Identity<'_>,
    topology:&OverlayRoots,path:&str)->Result<String> {
    let path=overlay_canonical(fs,id,topology.upper(),topology.lowers(),path,false,false)?;
    let rows=overlay_resolve(fs,id,topology.upper(),topology.lowers(),&path)?;
    let (scope,ino,kind)=rows[0];
    check_scope_inode(fs,scope.ino,ino)?;
    if kind!=FT_SYMLINK {return Err(AuthorizationError::InvalidPath);}
    Ok(fs.readlink(ino)?)
}
pub(crate) fn overlay_directory_identity<D:BlockDevice>(fs:&mut Sosofs<D>,id:Identity<'_>,
    topology:&OverlayRoots,path:&str)->Result<(u64,String)> {
    let path=overlay_canonical(fs,id,topology.upper(),topology.lowers(),path,true,false)?;
    let rows=overlay_resolve(fs,id,topology.upper(),topology.lowers(),&path)?;
    for &(_,ino,kind) in &rows {
        if kind!=FT_DIR {return Err(FsError::NotADir.into());}
        if !permits(id,fs.inode_permissions(ino)?,Access::SEARCH){return Err(AuthorizationError::Denied);}
    }
    Ok((rows[0].1,path))
}
pub(crate) fn overlay_directory_path_for_inode<D:BlockDevice>(fs:&mut Sosofs<D>,id:Identity<'_>,
    topology:&OverlayRoots,ino:u64,hint:&str)->Result<String> {
    let ancestors=directory_ancestors(fs,ino)?;
    let mut matching=core::iter::once(topology.upper()).chain(topology.lowers().iter().copied())
        .filter(|root|ancestors.contains(&root.ino));
    let scope=matching.next().ok_or(AuthorizationError::Denied)?;
    if matching.next().is_some(){return Err(FsError::Corrupt.into());}
    let path=AuthorizedV12::scoped(fs,id,0o077,scope)?.directory_path_for_inode(ino,hint)?;
    let rows=overlay_resolve(fs,id,topology.upper(),topology.lowers(),&path)?;
    if !rows.contains(&(scope,ino,FT_DIR)){return Err(AuthorizationError::Denied);}
    for (_,dir,kind) in rows {
        if kind!=FT_DIR || !permits(id,fs.inode_permissions(dir)?,Access::SEARCH) {
            return Err(AuthorizationError::Denied);
        }
    }
    Ok(path)
}

/// Return the winning scope and inode type, not a raw inode authority.
/// Final symlinks are returned as links, never followed by this resolver.
pub(crate) fn overlay_entry<D: BlockDevice>(fs: &mut Sosofs<D>, id: Identity<'_>,
    upper: NamespaceRoot, lowers: &[NamespaceRoot], path: &str) -> Result<(NamespaceRoot,u8)> {
    let path=overlay_canonical(fs,id,upper,lowers,path,false,false)?;
    let rows = overlay_resolve(fs,id,upper,lowers,&path)?;
    let (scope,ino,kind) = rows[0];
    check_scope_inode(fs,scope.ino,ino)?;
    if kind != FT_SYMLINK && !permits(id,fs.inode_permissions(ino)?,Access::READ) {
        return Err(AuthorizationError::Denied);
    }
    Ok((scope,kind))
}

/// Merge names from the resolved directory candidates, bounded before
/// allocation. This is a snapshot for a future overlay directory lease,
/// not a Linux getdents cookie or an untrusted inode handle.
pub(crate) fn overlay_names<D: BlockDevice>(fs: &mut Sosofs<D>, id: Identity<'_>,
    upper: NamespaceRoot, lowers: &[NamespaceRoot], path: &str) -> Result<Vec<(String,u8)>> {
    use crate::layout::{Key,KIND_DIRENT,DirentItem,ITEM_PAYLOAD};
    use zerocopy::FromBytes;
    let path=overlay_canonical(fs,id,upper,lowers,path,true,false)?;
    let active=overlay_resolve(fs,id,upper,lowers,&path)?;
    let mut names=alloc::collections::BTreeMap::new();
    let mut hidden=alloc::collections::BTreeSet::new();
    let mut budget=catalog_item_budget(fs);
    for (scope,dir,kind) in active {
        if kind != FT_DIR {return Err(FsError::NotADir.into());}
        check_scope_inode(fs,scope.ino,dir)?;
        if !permits(id,fs.inode_permissions(dir)?,Access::LIST_DIRECTORY) {
            return Err(AuthorizationError::Denied);
        }
        let markers=whiteout_directory(fs,scope,dir,scope==upper)?;
        if let Some(marker_dir)=markers {
            let (min,end)=Key::range(marker_dir,KIND_DIRENT);
            let mut rows:Vec<[u8;ITEM_PAYLOAD]>=Vec::new();
            let mut failed=false;
            fs.find_first(min,end,&mut |payload| {
                if budget==0 || rows.try_reserve(1).is_err() {failed=true;return true;}
                budget-=1; rows.push(*payload); false
            })?;
            if failed {return Err(FsError::NoSpace.into());}
            for payload in rows {
                let (entry,_)=DirentItem::read_from_prefix(&payload).map_err(|_|FsError::Corrupt)?;
                if entry.name_len==0 || usize::from(entry.name_len)>NAME_MAX {return Err(FsError::Corrupt.into());}
                let name=core::str::from_utf8(entry.name_bytes()).map_err(|_|FsError::Corrupt)?;
                AuthorizedV12::<D>::component(name)?;
                if name==OVERLAY_WHITEOUT_DIR || !whiteout_present(fs,scope,markers,name)? {
                    return Err(FsError::Corrupt.into());
                }
                hidden.insert(String::from(name));
            }
        }
        let (min,end)=Key::range(dir,KIND_DIRENT);
        let mut rows:Vec<[u8;ITEM_PAYLOAD]>=Vec::new();
        let mut failed=false;
        fs.find_first(min,end,&mut |payload| {
            if budget==0 || rows.try_reserve(1).is_err() {failed=true;return true;}
            budget-=1;
            rows.push(*payload);
            false
        })?;
        if failed {return Err(FsError::NoSpace.into());}
        for payload in rows {
            let (entry,_)=DirentItem::read_from_prefix(&payload).map_err(|_|FsError::Corrupt)?;
            if entry.name_len==0 || usize::from(entry.name_len)>NAME_MAX {return Err(FsError::Corrupt.into());}
            let name=core::str::from_utf8(entry.name_bytes()).map_err(|_|FsError::Corrupt)?;
            if name==V12_WHITEOUT_DIR && scope==upper {continue;}
            AuthorizedV12::<D>::component(name)?;
            if name==OVERLAY_WHITEOUT_DIR {return Err(AuthorizationError::Denied);}
            if names.contains_key(name) || scope!=upper && hidden.contains(name) {continue;}
            let ino=entry.child.get();
            check_scope_inode(fs,scope.ino,ino)?;
            fs.inode_permissions(ino)?;
            let kind=fs.stat_inode(ino)?.file_type;
            if !matches!(kind,FT_DIR|FT_FILE|FT_SYMLINK) {return Err(FsError::Corrupt.into());}
            names.insert(String::from(name),kind);
        }
    }
    Ok(names.into_iter().collect())
}

/// Plan a copy-up of the actual visible entry and all missing upper
/// parents before any allocation or write. All sources are checked
/// through merged lookup, so a hidden lower entry cannot supply a parent.
pub(crate) fn copy_up_visible<D: BlockDevice>(fs: &mut Sosofs<D>, id: Identity<'_>,
    upper: NamespaceRoot, lowers: &[NamespaceRoot], path: &str) -> Result<()> {
    let canonical=overlay_canonical(fs,id,upper,lowers,path,false,false)?;
    let path=canonical.as_str();
    let (winner, _) = overlay_entry(fs,id,upper,lowers,path)?;
    if winner == upper {return Ok(());}
    if path == "/" {return Err(AuthorizationError::InvalidPath);}
    let (parent,entries,extra,_) = plan_upper_path(fs,id,upper,lowers,path)?;
    check_quota_geometry(fs,Some(upper),extra,entries.len())?;
    fs.copy_up_chain_owned(parent,&entries)?;
    Ok(())
}

/// Resolve a canonical overlay path and prepare an unpublished upper
/// chain. The final inode can be a file; callers preparing a parent
/// directory must first require a directory at that virtual path.
fn plan_upper_path<'p,D:BlockDevice>(fs:&mut Sosofs<D>, id:Identity<'_>,
    upper:NamespaceRoot, lowers:&[NamespaceRoot], path:&'p str)
    -> Result<(u64,Vec<(u64,&'p str,InodePermissions)>,u64,InodePermissions)> {
    let mut entries = Vec::new();
    let mut parent = upper.ino;
    let mut parent_perms = fs.inode_permissions(parent)?;
    if path=="/" {return Ok((parent,entries,0,parent_perms));}
    let mut prefix = String::new();
    let mut parts = path[1..].split('/').peekable();
    let mut extra = 0u64;
    let mut depth = 0usize;
    while let Some(name) = parts.next() {
        depth += 1;
        if depth > 64 {return Err(AuthorizationError::InvalidPath);}
        AuthorizedV12::<D>::component(name)?;
        prefix.push('/');
        prefix.push_str(name);
        let rows = overlay_resolve(fs,id,upper,lowers,&prefix)?;
        let (scope,ino,kind) = rows[0];
        if parts.peek().is_some() && kind != FT_DIR {return Err(FsError::NotADir.into());}
        let mut perms = fs.inode_permissions(ino)?;
        if scope == upper {
            if !entries.is_empty() || kind != FT_DIR {return Err(FsError::Corrupt.into());}
            if !permits(id,perms,Access::SEARCH) {return Err(AuthorizationError::Denied);}
            parent = ino;
            parent_perms = perms;
            continue;
        }
        if !permits(id,parent_perms,Access::CHANGE_DIRECTORY) || parent_perms.mode & 0o2000 != 0 {
            return Err(AuthorizationError::Denied);
        }
        match kind {
            FT_DIR if !permits(id,perms,Access::LIST_DIRECTORY) => return Err(AuthorizationError::Denied),
            FT_FILE if !permits(id,perms,Access::READ) => return Err(AuthorizationError::Denied),
            FT_DIR | FT_FILE | FT_SYMLINK => {},
            _ => return Err(FsError::Corrupt.into()),
        }
        perms.mode &= if kind == FT_DIR {0o1777} else {0o777};
        if kind != FT_DIR {
            let st = fs.stat_inode(ino)?;
            // Until alias-aware copy-up exists, never split a lower inode.
            if st.nlink()!=1 {return Err(AuthorizationError::Denied);}
            extra = st.size.get();
        }
        entries.try_reserve(1).map_err(|_|FsError::NoSpace)?;
        entries.push((ino,name,perms));
        parent_perms = perms;
    }
    Ok((parent,entries,extra,parent_perms))
}

/// Create a directory or symlink only when the merged name is absent.
/// The parent must be an existing visible directory, not a dangling
/// link or a missing component. Authorization precedes all copy-up.
pub(crate) fn overlay_create<D:BlockDevice>(fs:&mut Sosofs<D>,id:Identity<'_>,
    topology:&OverlayRoots,path:&str,target:Option<&str>,mode:u16,umask:u16,mtime:u64)->Result<()> {
    if topology.upper().read_only {return Err(AuthorizationError::Denied);}
    AuthorizedV12::<D>::component(path.rsplit('/').next().ok_or(AuthorizationError::InvalidPath)?)?;
    let upper=topology.upper();let lowers=topology.lowers();
    let canonical=overlay_canonical(fs,id,upper,lowers,path,false,true)?;
    match overlay_resolve(fs,id,upper,lowers,&canonical) {
        Ok(_)=>return Err(FsError::Exists.into()),
        Err(AuthorizationError::Filesystem(FsError::NotFound))=>{},
        Err(e)=>return Err(e),
    }
    let (prefix,name)=canonical.rsplit_once('/').ok_or(AuthorizationError::InvalidPath)?;
    let prefix=if prefix.is_empty(){"/"}else{prefix};
    let (anchor,parents,extra,parent_perms)=plan_upper_path(fs,id,upper,lowers,prefix)?;
    if extra!=0 {return Err(FsError::Corrupt.into());}
    let mut perms=creation_permissions(id,parent_perms,mode,umask,target.is_none())
        .ok_or(AuthorizationError::Denied)?;
    if target.is_some(){perms.mode=0o777;}
    check_quota_geometry(fs,Some(upper),target.map_or(0,|t|t.len() as u64),
        parents.len()+1)?;
    fs.overlay_create_owned(anchor,&parents,name,target,perms,mtime)?;
    Ok(())
}

#[derive(Clone,Copy)]
pub enum OverlayUpdate {
    Chmod(u16), Chown(Option<u32>,Option<u32>), Utime(u64), Truncate(u64),
}

/// Authorize metadata/resize on the visible inode before creating any
/// upper copy. No ownership transfer or mutation of the virtual root.
/// The lower object is never changed, even on a failed publication.
pub(crate) fn overlay_update<D:BlockDevice>(fs:&mut Sosofs<D>,id:Identity<'_>,
    topology:&OverlayRoots,path:&str,update:OverlayUpdate,now:u64)->Result<()> {
    if topology.upper().read_only {return Err(AuthorizationError::Denied);}
    let upper=topology.upper();let lowers=topology.lowers();
    let canonical=overlay_canonical(fs,id,upper,lowers,path,true,false)?;
    if canonical=="/" {return Err(AuthorizationError::Denied);}
    let rows=overlay_resolve(fs,id,upper,lowers,&canonical)?;
    let (scope,ino,kind)=rows[0];
    check_scope_inode(fs,scope.ino,ino)?;
    let old=fs.stat_inode(ino)?;
    let mut p=fs.inode_permissions(ino)?;
    if scope!=upper {p.mode &= if kind==FT_DIR{0o1777}else{0o777};}
    let (perms,mtime,size)=match update {
        OverlayUpdate::Chmod(mode)=>{
            if !permits_chmod(id,p,mode){return Err(AuthorizationError::Denied);}
            p.mode=mode;(Some(p),None,None)
        },
        OverlayUpdate::Chown(uid,gid)=>{
            if id.uid!=p.uid || id.uid==u32::MAX || uid.is_some_and(|u|u!=p.uid) {
                return Err(AuthorizationError::Denied);
            }
            let Some(gid)=gid else{return Ok(());};
            if gid==u32::MAX || !id.in_group(gid){return Err(AuthorizationError::Denied);}
            if p.gid==gid{return Ok(());}
            p.gid=gid;p.mode&=!0o6000;(Some(p),None,None)
        },
        OverlayUpdate::Utime(t)=>{
            if id.uid!=p.uid || id.uid==u32::MAX{return Err(AuthorizationError::Denied);}
            (None,Some(t),None)
        },
        OverlayUpdate::Truncate(n)=>{
            if kind!=FT_FILE{return Err(FsError::NotAFile.into());}
            if !permits(id,p,Access::WRITE){return Err(AuthorizationError::Denied);}
            if n==old.size.get(){return Ok(());}
            if n.saturating_sub(old.size.get())>1024*1024 || usize::try_from(n).is_err(){
                return Err(AuthorizationError::InvalidPath);
            }
            (None,None,Some(n))
        },
    };
    if scope==upper {
        if let Some(n)=size {check_quota_growth(fs,Some(upper),n.saturating_sub(old.size.get()))?;}
        fs.overlay_update_owned(upper.ino,&[],ino,perms,mtime,size,now,&[])?;
        return Ok(());
    }
    if kind!=FT_DIR && kind!=FT_FILE && old.nlink()!=1 {return Err(AuthorizationError::Denied);}
    // A lower write-only file may be truncated to zero without reading
    // its data. Every other copy must obey existing read/list policy.
    let (anchor,entries,extra)=if size==Some(0) || kind==FT_FILE && old.nlink()!=1 {
        let (prefix,name)=canonical.rsplit_once('/').ok_or(AuthorizationError::InvalidPath)?;
        let prefix=if prefix.is_empty(){"/"}else{prefix};
        let (anchor,mut entries,extra,parent_perms)=plan_upper_path(fs,id,upper,lowers,prefix)?;
        if extra!=0 || !permits(id,parent_perms,Access::CHANGE_DIRECTORY) || parent_perms.mode&0o2000!=0 {
            return Err(AuthorizationError::Denied);
        }
        entries.try_reserve(1).map_err(|_|FsError::NoSpace)?;
        let mut original=fs.inode_permissions(ino)?;
        original.mode&=0o777;
        if size!=Some(0) && !permits(id,original,Access::READ){return Err(AuthorizationError::Denied);}
        entries.push((ino,name,original));(anchor,entries,size.unwrap_or(old.size.get()))
    }else{
        let (anchor,entries,extra,_)=plan_upper_path(fs,id,upper,lowers,&canonical)?;
        // Charge final size rather than a transient, unpublished copy.
        (anchor,entries,size.unwrap_or(extra))
    };
    let (aliases,cost)=if kind==FT_FILE {plan_overlay_aliases(fs,id,upper,lowers,&canonical,ino,entries.len())?}
        else{(Vec::new(),entries.len())};
    check_quota_geometry(fs,Some(upper),extra,cost)?;
    fs.overlay_update_owned(anchor,&entries,ino,perms,mtime,size,now,&aliases)?;
    Ok(())
}

/// Link a visible regular file to a new name. A lower source must be
/// copied first, with every visible alias and the new link published together.
pub(crate) fn overlay_link<D:BlockDevice>(fs:&mut Sosofs<D>,id:Identity<'_>,
    topology:&OverlayRoots,old:&str,new:&str)->Result<()> {
    if topology.upper().read_only {return Err(AuthorizationError::Denied);}
    let upper=topology.upper();let lowers=topology.lowers();
    AuthorizedV12::<D>::component(new.rsplit('/').next().ok_or(AuthorizationError::InvalidPath)?)?;
    let old=overlay_canonical(fs,id,upper,lowers,old,true,false)?;
    let new=overlay_canonical(fs,id,upper,lowers,new,false,true)?;
    let rows=overlay_resolve(fs,id,upper,lowers,&old)?;
    let (scope,source,kind)=rows[0];
    check_scope_inode(fs,scope.ino,source)?;
    let mut perms=fs.inode_permissions(source)?;
    if kind!=FT_FILE || id.uid!=perms.uid || id.uid==u32::MAX {
        return Err(AuthorizationError::Denied);
    }
    match overlay_resolve(fs,id,upper,lowers,&new) {
        Ok(_)=>return Err(FsError::Exists.into()),
        Err(AuthorizationError::Filesystem(FsError::NotFound))=>{},
        Err(e)=>return Err(e),
    }
    let source_upper=scope==upper;
    let st=fs.stat_inode(source)?;
    if !source_upper && !permits(id,perms,Access::READ) {
        return Err(AuthorizationError::Denied);
    }
    let (op,old_name)=old.rsplit_once('/').ok_or(AuthorizationError::InvalidPath)?;
    let (np,new_name)=new.rsplit_once('/').ok_or(AuthorizationError::InvalidPath)?;
    let op=if op.is_empty(){"/"}else{op};
    let np=if np.is_empty(){"/"}else{np};
    let (oa,ops,oe,old_perms)=plan_upper_path(fs,id,upper,lowers,op)?;
    let (na,nps,ne,new_perms)=plan_upper_path(fs,id,upper,lowers,np)?;
    if oe!=0 || ne!=0 || !permits(id,new_perms,Access::CHANGE_DIRECTORY)
        || new_perms.mode&0o2000!=0 || !source_upper && (
            !permits(id,old_perms,Access::CHANGE_DIRECTORY) || old_perms.mode&0o2000!=0) {
        return Err(AuthorizationError::Denied);
    }
    perms.mode &= 0o777;
    let cost=ops.len()+nps.len()+1+usize::from(!source_upper);
    let (aliases,cost)=if source_upper {(Vec::new(),cost)}
        else{plan_overlay_aliases(fs,id,upper,lowers,&old,source,cost)?};
    check_quota_geometry(fs,Some(upper),if source_upper{0}else{st.size.get()},
        cost)?;
    fs.overlay_link_owned(oa,&ops,old_name,na,&nps,new_name,source,source_upper,perms,&aliases)?;
    Ok(())
}

/// Remove a visible file or literal symlink without modifying any lower
/// layer. All permissions and metadata are checked before one CoW
/// publication of missing parents, removal and persistent whiteout.
pub(crate) fn overlay_unlink<D:BlockDevice>(fs:&mut Sosofs<D>, id:Identity<'_>,
    upper:NamespaceRoot, lowers:&[NamespaceRoot], path:&str, mtime:u64) -> Result<()> {
    if upper.read_only {return Err(AuthorizationError::Denied);}
    overlay_remove(fs,id,upper,lowers,path,false,mtime)
}

pub(crate) fn overlay_rmdir<D:BlockDevice>(fs:&mut Sosofs<D>, id:Identity<'_>,
    upper:NamespaceRoot, lowers:&[NamespaceRoot], path:&str, mtime:u64) -> Result<()> {
    if upper.read_only {return Err(AuthorizationError::Denied);}
    overlay_remove(fs,id,upper,lowers,path,true,mtime)
}

fn overlay_remove<D:BlockDevice>(fs:&mut Sosofs<D>, id:Identity<'_>,
    upper:NamespaceRoot, lowers:&[NamespaceRoot], path:&str, directory:bool, mtime:u64) -> Result<()> {
    // Do not turn a final dot or slash into authority to remove its
    // canonical ancestor. Mutating operations require a literal leaf.
    let leaf=path.rsplit('/').next().ok_or(AuthorizationError::InvalidPath)?;
    AuthorizedV12::<D>::component(leaf)?;
    let canonical=overlay_canonical(fs,id,upper,lowers,path,false,false)?;
    let path=canonical.as_str();
    if path=="/" {return Err(AuthorizationError::InvalidPath);}
    let rows=overlay_resolve(fs,id,upper,lowers,path)?;
    let (scope,victim,kind)=rows[0];
    if directory {
        if kind!=FT_DIR {return Err(FsError::NotADir.into());}
    } else if !matches!(kind,FT_FILE|FT_SYMLINK) {return Err(FsError::NotAFile.into());}
    let (prefix,name)=path.rsplit_once('/').ok_or(AuthorizationError::InvalidPath)?;
    AuthorizedV12::<D>::component(name)?;
    let prefix=if prefix.is_empty(){"/"}else{prefix};
    let parent_rows=overlay_resolve(fs,id,upper,lowers,prefix)?;
    let (_,visible_parent,parent_kind)=parent_rows[0];
    if parent_kind!=FT_DIR {return Err(FsError::NotADir.into());}
    let victim_perms=fs.inode_permissions(victim)?;
    if !permits_remove(id,fs.inode_permissions(visible_parent)?,victim_perms) {
        return Err(AuthorizationError::Denied);
    }
    // Check merged emptiness, including lower children hidden by valid
    // whiteouts, before allocating or modifying the upper tree.
    if directory && !overlay_names(fs,id,upper,lowers,path)?.is_empty() {
        return Err(FsError::DirNotEmpty.into());
    }
    let (anchor,parents,extra,perms)=plan_upper_path(fs,id,upper,lowers,prefix)?;
    if extra!=0 || !permits_remove(id,perms,victim_perms) || perms.mode & 0o2000 != 0 {
        return Err(AuthorizationError::Denied);
    }
    let markers=if parents.is_empty(){whiteout_directory(fs,upper,anchor,true)?}else{None};
    let already=whiteout_present(fs,upper,markers,name)?;
    let remove_upper=scope==upper;
    // A whiteout only hides a lower entry of the same name. Removing an
    // upper-only entry must free its metadata: otherwise a namespace at
    // its item quota could not delete anything.
    let mut shadows_lower=!remove_upper;
    for &(layer,dir,_) in &parent_rows {
        if layer==upper || shadows_lower {continue;}
        match fs.lookup(dir,name) {
            Ok(_)=>shadows_lower=true,
            Err(FsError::NotFound)=>{},
            Err(e)=>return Err(e.into()),
        }
    }
    let new_entries=if shadows_lower {
        parents.len()+usize::from(markers.is_none())+usize::from(!already)
    } else {parents.len()};
    let net_entries=new_entries.saturating_sub(usize::from(remove_upper));
    // Metadata costs entries but no logical data. Allow cleanup even if
    // the configured byte quota was lowered below current use.
    if upper.quota_bytes!=0 && net_entries!=0 {
        check_quota_geometry(fs,Some(upper.with_quota(u64::MAX)),0,net_entries)?;
    }
    fs.whiteout_owned(anchor,&parents,name,remove_upper,directory,shadows_lower,mtime)?;
    Ok(())
}

/// A copy plan for a merged directory rename. Parent references never
/// leave the exclusively borrowed volume; indices refer to earlier nodes.
#[derive(Clone, Copy)]
pub(crate) enum OverlayTreeParent { Root, Existing(u64), Copied(usize) }
pub(crate) struct OverlayAliasPlan {
    pub anchor:u64,
    pub parents:Vec<(u64,String,InodePermissions)>,
    pub name:String,
}

fn plan_overlay_aliases<D:BlockDevice>(fs:&mut Sosofs<D>,id:Identity<'_>,
    upper:NamespaceRoot,lowers:&[NamespaceRoot],path:&str,source:u64,
    mut entry_cost:usize)->Result<(Vec<OverlayAliasPlan>,usize)> {
    plan_overlay_aliases_excluding(fs,id,upper,lowers,path,source,entry_cost,None,1)
}

fn plan_overlay_aliases_excluding<D:BlockDevice>(fs:&mut Sosofs<D>,id:Identity<'_>,
    upper:NamespaceRoot,lowers:&[NamespaceRoot],path:&str,source:u64,
    mut entry_cost:usize,subtree:Option<&str>,internal:usize)->Result<(Vec<OverlayAliasPlan>,usize)> {
    let count=fs.stat_inode(source)?.nlink() as usize;
    let mut aliases=Vec::new();
    if count==internal {return Ok((aliases,entry_cost));}
    if count>4096 || count==0 {return Err(AuthorizationError::Denied);}
    let mut pending=alloc::vec![String::from("/")];
    let mut budget=4096usize;
    while let Some(dir)=pending.pop() {
        let names=overlay_names(fs,id,upper,lowers,&dir)?;
        budget=budget.checked_sub(names.len()).ok_or(FsError::NoSpace)?;
        for (other,kind) in names {
            let candidate=alloc::format!("{}/{}",dir.trim_end_matches('/'),other);
            if candidate.len()>4096 {return Err(AuthorizationError::InvalidPath);}
            if subtree.is_some_and(|root|candidate==root || candidate.strip_prefix(root).is_some_and(|tail|tail.starts_with('/'))) {continue;}
            if kind==FT_DIR {
                pending.try_reserve(1).map_err(|_|FsError::NoSpace)?;
                pending.push(candidate);
            } else if kind==FT_FILE && candidate!=path {
                let rows=overlay_resolve(fs,id,upper,lowers,&candidate)?;
                if rows[0].1!=source {continue;}
                let (base,chain,bytes,p)=plan_upper_path(fs,id,upper,lowers,&dir)?;
                if bytes!=0 || !permits(id,p,Access::CHANGE_DIRECTORY) || p.mode&0o2000!=0 {
                    return Err(AuthorizationError::Denied);
                }
                entry_cost=entry_cost.checked_add(chain.len()+1).ok_or(FsError::NoSpace)?;
                if entry_cost>4096 {return Err(FsError::NoSpace.into());}
                aliases.try_reserve(1).map_err(|_|FsError::NoSpace)?;
                aliases.push(OverlayAliasPlan{anchor:base,
                    parents:chain.into_iter().map(|(i,n,p)|(i,String::from(n),p)).collect(),
                    name:other});
            }
        }
    }
    if aliases.len()+internal!=count {return Err(AuthorizationError::Denied);}
    Ok((aliases,entry_cost))
}

pub(crate) struct OverlayCopyNode {
    pub parent:OverlayTreeParent,
    pub source:u64,
    pub name:String,
    pub perms:InodePermissions,
}

/// Materialize only visible lower entries. Upper inodes and hardlinks
/// remain in place. Bound work before publication; reject lower files
/// with multiple names until overlay hardlink indexing is implemented.
fn plan_overlay_tree<D:BlockDevice>(fs:&mut Sosofs<D>, id:Identity<'_>,
    upper:NamespaceRoot, lowers:&[NamespaceRoot], path:&str)
    -> Result<(Vec<OverlayCopyNode>,u64,Vec<(u64,Vec<OverlayAliasPlan>)>,usize)> {
    let mut plan=Vec::new();
    let mut pending=alloc::vec![(String::from(path),OverlayTreeParent::Root,0usize)];
    let mut budget=512usize;
    let mut bytes=0u64;
    let mut aliases=alloc::collections::BTreeMap::<u64,(usize,usize)>::new();
    while let Some((dir,parent,depth))=pending.pop() {
        if depth>=64 {return Err(AuthorizationError::InvalidPath);}
        let rows=overlay_resolve(fs,id,upper,lowers,&dir)?;
        // An exclusively upper subtree has no lower contributions to
        // materialize, including an opaque directory.
        if rows.len()==1 && rows[0].0==upper {continue;}
        let dir_perms=fs.inode_permissions(rows[0].1)?;
        let names=overlay_names(fs,id,upper,lowers,&dir)?;
        budget=budget.checked_sub(names.len()).ok_or(FsError::NoSpace)?;
        for (name,kind) in names {
            let child=alloc::format!("{dir}/{name}");
            let candidates=overlay_resolve(fs,id,upper,lowers,&child)?;
            let (scope,ino,actual)=candidates[0];
            if kind!=actual {return Err(FsError::Corrupt.into());}
            let child_parent=if scope==upper {
                OverlayTreeParent::Existing(ino)
            }else{
                let mut perms=fs.inode_permissions(ino)?;
                if !permits(id,dir_perms,Access::CHANGE_DIRECTORY) || dir_perms.mode & 0o2000 != 0 {
                    return Err(AuthorizationError::Denied);
                }
                match kind {
                    FT_DIR if !permits(id,perms,Access::LIST_DIRECTORY)=>return Err(AuthorizationError::Denied),
                    FT_FILE if !permits(id,perms,Access::READ)=>return Err(AuthorizationError::Denied),
                    FT_DIR|FT_FILE|FT_SYMLINK=>{},
                    _=>return Err(FsError::Corrupt.into()),
                }
                let st=fs.stat_inode(ino)?;
                if kind==FT_SYMLINK && st.nlink()!=1 {return Err(AuthorizationError::Denied);}
                if kind!=FT_DIR {
                    let count=aliases.entry(ino).or_insert((0,st.nlink() as usize));
                    if count.0==0 {
                        bytes=bytes.checked_add(st.size.get()).ok_or(FsError::NoSpace)?;
                        if bytes>16*1024*1024 {return Err(FsError::NoSpace.into());}
                    }
                    count.0+=1;
                }
                perms.mode &= if kind==FT_DIR {0o1777}else{0o777};
                let index=plan.len();
                plan.try_reserve(1).map_err(|_|FsError::NoSpace)?;
                plan.push(OverlayCopyNode{parent,source:ino,name,perms});
                OverlayTreeParent::Copied(index)
            };
            if kind==FT_DIR {
                pending.try_reserve(1).map_err(|_|FsError::NoSpace)?;
                pending.push((child,child_parent,depth+1));
            }
        }
    }
    let mut external=Vec::new();
    let mut cost=0usize;
    for (ino,(seen,expected)) in aliases {
        if seen>expected {return Err(FsError::Corrupt.into());}
        if seen!=expected {
            let (outside,next)=plan_overlay_aliases_excluding(fs,id,upper,lowers,path,ino,cost,Some(path),seen)?;
            cost=next;
            external.try_reserve(1).map_err(|_|FsError::NoSpace)?;
            external.push((ino,outside));
        }
    }
    Ok((plan,bytes,external,cost))
}

/// Rename an entry in the merged view. Do not follow the final link on
/// either side. Directory moves materialize visible lower descendants
/// within a bounded transaction and make the destination opaque.
pub(crate) fn overlay_rename<D:BlockDevice>(fs:&mut Sosofs<D>, id:Identity<'_>,
    upper:NamespaceRoot, lowers:&[NamespaceRoot], old:&str, new:&str, mtime:u64) -> Result<()> {
    if upper.read_only {return Err(AuthorizationError::Denied);}
    for path in [old,new] {
        AuthorizedV12::<D>::component(path.rsplit('/').next().ok_or(AuthorizationError::InvalidPath)?)?;
    }
    let old_canonical=overlay_canonical(fs,id,upper,lowers,old,false,false)?;
    let new_canonical=overlay_canonical(fs,id,upper,lowers,new,false,true)?;
    let (old,new)=(old_canonical.as_str(),new_canonical.as_str());
    if old=="/" || new=="/" {return Err(AuthorizationError::InvalidPath);}
    let (old_prefix,old_name)=old.rsplit_once('/').ok_or(AuthorizationError::InvalidPath)?;
    let (new_prefix,new_name)=new.rsplit_once('/').ok_or(AuthorizationError::InvalidPath)?;
    AuthorizedV12::<D>::component(old_name)?;
    AuthorizedV12::<D>::component(new_name)?;
    if old_name==OVERLAY_WHITEOUT_DIR || new_name==OVERLAY_WHITEOUT_DIR {
        return Err(AuthorizationError::Denied);
    }
    let old_prefix=if old_prefix.is_empty(){"/"}else{old_prefix};
    let new_prefix=if new_prefix.is_empty(){"/"}else{new_prefix};
    let source_rows=overlay_resolve(fs,id,upper,lowers,old)?;
    let (scope,source,kind)=source_rows[0];
    if !matches!(kind,FT_DIR|FT_FILE|FT_SYMLINK) {return Err(FsError::NotAFile.into());}
    let directory=kind==FT_DIR;
    // Compare canonical component boundaries, never an untrusted
    // spelling. This catches moves into the source through symlinks.
    if directory && new_prefix.strip_prefix(old).is_some_and(|tail|tail.is_empty() || tail.starts_with('/')) {
        return Err(AuthorizationError::InvalidPath);
    }
    let mut source_perms=fs.inode_permissions(source)?;
    let old_rows=overlay_resolve(fs,id,upper,lowers,old_prefix)?;
    let new_rows=overlay_resolve(fs,id,upper,lowers,new_prefix)?;
    if old_rows[0].2!=FT_DIR || new_rows[0].2!=FT_DIR {return Err(FsError::NotADir.into());}
    let old_perms=fs.inode_permissions(old_rows[0].1)?;
    let new_perms=fs.inode_permissions(new_rows[0].1)?;
    if !permits_remove(id,old_perms,source_perms)
        || !permits(id,new_perms,Access::CHANGE_DIRECTORY) {
        return Err(AuthorizationError::Denied);
    }
    let victim=match overlay_resolve(fs,id,upper,lowers,new) {
        Ok(rows)=>{
            let (scope,ino,kind)=rows[0];
            if directory {
                if kind!=FT_DIR {return Err(FsError::NotADir.into());}
            } else if !matches!(kind,FT_FILE|FT_SYMLINK) {return Err(FsError::NotAFile.into());}
            let perms=fs.inode_permissions(ino)?;
            if !permits_remove(id,new_perms,perms) {return Err(AuthorizationError::Denied);}
            Some((scope,ino,perms))
        },
        Err(AuthorizationError::Filesystem(FsError::NotFound))=>None,
        Err(e)=>return Err(e),
    };
    if victim.is_some_and(|(s,ino,_)|s==scope && ino==source) {return Ok(());}
    // Symlink hardlinks are not supported by the native link primitive.
    if scope!=upper && kind==FT_SYMLINK && fs.stat_inode(source)?.nlink()!=1 {
        return Err(AuthorizationError::Denied);
    }
    if directory && victim.is_some() && !overlay_names(fs,id,upper,lowers,new)?.is_empty() {
        return Err(FsError::DirNotEmpty.into());
    }
    if directory && scope!=upper && !permits(id,source_perms,Access::LIST_DIRECTORY) {
        return Err(AuthorizationError::Denied);
    }
    let (tree,tree_bytes,external,external_cost)=if directory {plan_overlay_tree(fs,id,upper,lowers,old)?}else{(Vec::new(),0,Vec::new(),0)};
    if scope!=upper && kind==FT_FILE && !permits(id,source_perms,Access::READ) {
        return Err(AuthorizationError::Denied);
    }
    let (old_anchor,old_parents,old_extra,old_effective)=plan_upper_path(fs,id,upper,lowers,old_prefix)?;
    let (new_anchor,new_parents,new_extra,new_effective)=plan_upper_path(fs,id,upper,lowers,new_prefix)?;
    if old_extra!=0 || new_extra!=0 || old_effective.mode & 0o2000 != 0
        || new_effective.mode & 0o2000 != 0
        || !permits_remove(id,old_effective,source_perms)
        || !permits(id,new_effective,Access::CHANGE_DIRECTORY)
        || victim.is_some_and(|(_,_,p)|!permits_remove(id,new_effective,p)) {
        return Err(AuthorizationError::Denied);
    }
    let source_upper=scope==upper;
    let markers=if old_parents.is_empty(){whiteout_directory(fs,upper,old_anchor,true)?}else{None};
    let already=whiteout_present(fs,upper,markers,old_name)?;
    let victim_upper=victim.filter(|(s,_,_)|*s==upper);
    let freed=if let Some((_,ino,_))=victim_upper {
        let st=fs.stat_inode(ino)?;
        if !directory && st.nlink()==1 {st.size.get()}else{0}
    }else{0};
    let copied=if source_upper || directory {0}else{fs.stat_inode(source)?.size.get()};
    let copied=copied.checked_add(tree_bytes).ok_or(FsError::NoSpace)?;
    // Parent chains can share a prefix. Overestimate the entry cost
    // safely rather than risk admitting growth past the configured limit.
    let new_entries=old_parents.len()+new_parents.len()+usize::from(markers.is_none())
        +usize::from(!already)+usize::from(!source_upper)
        +tree.len()+external_cost+if directory {2}else{0};
    let (aliases,new_entries)=if !source_upper && kind==FT_FILE {
        plan_overlay_aliases(fs,id,upper,lowers,old,source,new_entries)?
    } else {(Vec::new(),new_entries)};
    let growth_entries=new_entries.saturating_sub(usize::from(victim_upper.is_some()));
    let growth_bytes=copied.saturating_sub(freed);
    if growth_bytes!=0 {
        check_quota_geometry(fs,Some(upper),growth_bytes,growth_entries)?;
    } else if upper.quota_bytes!=0 && growth_entries!=0 {
        check_quota_geometry(fs,Some(upper.with_quota(u64::MAX)),0,growth_entries)?;
    }
    source_perms.mode &= if directory {0o1777}else{0o777};
    fs.overlay_rename_owned(old_anchor,&old_parents,old_name,new_anchor,&new_parents,new_name,
        source,source_upper,source_perms,directory,&tree,mtime,&aliases,&external)?;
    Ok(())
}

/// A copy-up request is made only by a trusted layer resolver, using the
/// same virtual name on two disjoint mount capabilities. Until merged
/// component lookup exists, reject symlink parents and dot components
/// rather than resolving them separately in different layers.
pub(crate) fn copy_up_entry<D: BlockDevice>(fs: &mut Sosofs<D>, identity: Identity<'_>,
    lower: NamespaceRoot, upper: NamespaceRoot, path: &str) -> Result<()> {
    if !lower.read_only || upper.read_only || roots_overlap(fs, lower, upper)? {
        return Err(AuthorizationError::Denied);
    }
    if !path.starts_with('/') || path.len() > 4096 || path == "/" {
        return Err(AuthorizationError::InvalidPath);
    }
    let (parent, name) = path.rsplit_once('/').ok_or(AuthorizationError::InvalidPath)?;
    AuthorizedV12::<D>::component(name)?;
    fn direct_parent<D: BlockDevice>(view: &mut AuthorizedV12<'_, '_, D>, parent: &str) -> Result<u64> {
        let mut dir = view.root;
        if parent.is_empty() { return Ok(dir); }
        for name in parent.strip_prefix('/').ok_or(AuthorizationError::InvalidPath)?.split('/') {
            AuthorizedV12::<D>::component(name)?;
            view.check(dir, Access::SEARCH)?;
            let next = view.fs.lookup(dir, name)?;
            view.check_scope(next)?;
            if view.fs.stat_inode(next)?.file_type != FT_DIR { return Err(FsError::NotADir.into()); }
            dir = next;
        }
        Ok(dir)
    }
    let (source, st, perms) = {
        let mut view = AuthorizedV12::scoped(fs, identity, 0o077, lower)?;
        let dir = direct_parent(&mut view, parent)?;
        view.check(dir, Access::SEARCH)?;
        let ino = view.fs.lookup(dir, name)?;
        view.check_scope(ino)?;
        let st = view.fs.stat_inode(ino)?;
        let mut perms = view.fs.inode_permissions(ino)?;
        match st.file_type {
            FT_DIR => view.check(ino, Access::LIST_DIRECTORY)?,
            FT_FILE => view.check(ino, Access::READ)?,
            FT_SYMLINK => {},
            _ => return Err(FsError::Corrupt.into()),
        }
        if st.file_type!=FT_DIR && st.nlink()!=1 {return Err(AuthorizationError::Denied);}
        // Never introduce set-ID semantics on a copied inode.
        perms.mode &= if st.file_type == FT_DIR { 0o1777 } else { 0o777 };
        (ino, st, perms)
    };
    let mut view = AuthorizedV12::scoped(fs, identity, 0o077, upper)?;
    let dir = direct_parent(&mut view, parent)?;
    view.check(dir, Access::CHANGE_DIRECTORY)?;
    if view.fs.inode_permissions(dir)?.mode & 0o2000 != 0 { return Err(AuthorizationError::Denied); }
    match view.fs.lookup(dir, name) {
        Ok(_) => return Err(FsError::Exists.into()),
        Err(FsError::NotFound) => {},
        Err(e) => return Err(e.into()),
    }
    let extra = if st.file_type == FT_DIR { 0 } else { st.size.get() };
    check_quota_new_entry(view.fs, Some(upper), extra)?;
    view.fs.copy_up_owned(source, dir, name, perms)?;
    Ok(())
}

/// Recount the namespace's live logical data (including inaccessible
/// files and symlink contents) by inode, without following symlinks.
/// Hardlinks are charged once; external links do not grant any authority.
/// Bound both traversal and memory; an incomplete count never permits
/// growth. This is not a reservation of physical CoW/metadata blocks.
/// Physical geometry bounds the maximum number of metadata items and
/// tree blocks, including the staged tree. This is a conservative work
/// bound, not a file, dirent or quota count imposed on the user.
fn catalog_item_budget<D:BlockDevice>(fs:&Sosofs<D>)->usize{
    usize::try_from(fs.block_count()).unwrap_or(usize::MAX)
        .saturating_mul(crate::layout::LEAF_CAP.saturating_add(1))
}

/// Reverse-reference verification may scan the complete tree once per
/// ancestor. Bound even that slow path by geometry; cycle checks and
/// exact reference accounting remain mandatory.
fn catalog_ancestry_budget<D:BlockDevice>(fs:&Sosofs<D>)->usize{
    let n=catalog_item_budget(fs);
    n.saturating_mul(n).saturating_add(n).saturating_mul(2)
}

fn check_quota_geometry<D:BlockDevice>(fs:&mut Sosofs<D>,scope:Option<NamespaceRoot>,
    extra:u64,new_entries:usize)->Result<()>{
    let budget=catalog_item_budget(fs);
    check_quota_admission(fs,scope,extra,new_entries,budget)
}

fn check_quota_growth<D: BlockDevice>(fs: &mut Sosofs<D>, scope: Option<NamespaceRoot>, extra: u64) -> Result<()> {
    if extra == 0 { return Ok(()); }
    check_quota_geometry(fs, scope, extra, 0)
}

fn check_quota_new_entry<D: BlockDevice>(fs: &mut Sosofs<D>, scope: Option<NamespaceRoot>, extra: u64) -> Result<()> {
    check_quota_geometry(fs, scope, extra, 1)
}

// Entry accounting bounds the live traversal even for empty files,
// directories and hardlink fan-out. A removal/overwrite is not charged.
/// Committed usage attributable to a writable root. Metadata items are
/// counted separately: global B-tree nodes and bitmap blocks cannot be
/// assigned exactly to an individual root.
#[derive(Clone,Copy,Debug,Default,PartialEq,Eq)]
pub struct RootStorageUsage {
    pub logical_bytes:u64,
    pub data_blocks:u64,
    pub inode_items:u64,
    pub dirent_items:u64,
    pub extent_items:u64,
}
impl RootStorageUsage {
    pub fn data_bytes(&self)->Option<u64> {
        self.data_blocks.checked_mul(block_dev::BLOCK_SIZE as u64)
    }
    /// Stable metadata charge in packed leaf-block equivalents. This is
    /// independent of unrelated B-tree splits, merges and record placement.
    /// Internal nodes and bitmap blocks remain volume-wide overhead, with
    /// transient allocations bounded by the transaction budget.
    pub fn metadata_leaf_equivalents(&self)->Option<u64> {
        let items=self.inode_items.checked_add(self.dirent_items)?
            .checked_add(self.extent_items)?;
        let capacity=crate::layout::LEAF_CAP as u64;
        Some(items.div_ceil(capacity))
    }
    pub fn metadata_payload_bytes(&self)->Option<u64> {
        self.inode_items.checked_add(self.dirent_items)?
            .checked_add(self.extent_items)?
            .checked_mul(crate::layout::LEAF_ENTRY as u64)
    }
    fn add(&mut self,other:Self)->Result<()> {
        self.logical_bytes=self.logical_bytes.checked_add(other.logical_bytes).ok_or(FsError::NoSpace)?;
        self.data_blocks=self.data_blocks.checked_add(other.data_blocks).ok_or(FsError::NoSpace)?;
        self.inode_items=self.inode_items.checked_add(other.inode_items).ok_or(FsError::NoSpace)?;
        self.dirent_items=self.dirent_items.checked_add(other.dirent_items).ok_or(FsError::NoSpace)?;
        self.extent_items=self.extent_items.checked_add(other.extent_items).ok_or(FsError::NoSpace)?;
        Ok(())
    }
}
pub(crate) fn root_storage_usage<D:BlockDevice>(fs:&mut Sosofs<D>,root:NamespaceRoot,
    budget:&mut usize)->Result<RootStorageUsage> {
    root_storage_usage_inner(fs,root,budget,None)
}

/// In strict mode, prove that all incoming names of the charged inodes
/// are contained in this root. The root itself has one external parent.
/// Use an independent, shared work budget for the reverse-reference scan.
fn root_storage_usage_inner<D:BlockDevice>(fs:&mut Sosofs<D>,root:NamespaceRoot,
    budget:&mut usize,reference_budget:Option<&mut usize>)->Result<RootStorageUsage> {
    use crate::layout::{Key,KIND_DIRENT,KIND_EXTENT,DirentItem,ExtentItem};
    use zerocopy::FromBytes;
    if fs.write_fenced {return Err(FsError::Io.into());}
    let mut usage=RootStorageUsage::default();
    let mut pending=alloc::vec![root.ino];
    let mut seen=alloc::collections::BTreeSet::new();
    let mut ranges=alloc::collections::BTreeMap::<u64,u64>::new();
    let mut references=alloc::collections::BTreeMap::<u64,(u64,u64)>::new();
    let blocks=fs.block_count();
    while let Some(ino)=pending.pop() {
        let st=fs.stat_inode(ino)?;
        if reference_budget.is_some() {
            let expected=if st.file_type==FT_DIR {1} else {u64::from(st.nlink())};
            let count=references.entry(ino).or_insert((0,expected));
            count.0=count.0.checked_add(1).ok_or(FsError::Corrupt)?;
            if count.0>count.1 {return Err(FsError::Corrupt.into());}
        }
        if !seen.insert(ino) {
            if st.file_type==FT_DIR {return Err(FsError::Corrupt.into());}
            continue;
        }
        *budget=budget.checked_sub(1).ok_or(FsError::NoSpace)?;
        usage.inode_items+=1;
        let mut error=None;
        match st.file_type {
            FT_DIR=>{
                let (min,max)=Key::range(ino,KIND_DIRENT);
                fs.find_first(min,max,&mut |payload|{
                    if *budget==0 || pending.try_reserve(1).is_err(){
                        error=Some(FsError::NoSpace);return true;
                    }
                    *budget-=1;
                    let Ok((entry,_))=DirentItem::read_from_prefix(payload) else{
                        error=Some(FsError::Corrupt);return true;
                    };
                    if entry.name_len==0 || usize::from(entry.name_len)>NAME_MAX {
                        error=Some(FsError::Corrupt);return true;
                    }
                    usage.dirent_items+=1;
                    pending.push(entry.child.get());
                    false
                })?;
            },
            FT_FILE|FT_SYMLINK=>{
                usage.logical_bytes=usage.logical_bytes.checked_add(st.size.get()).ok_or(FsError::NoSpace)?;
                let (min,max)=Key::range(ino,KIND_EXTENT);
                fs.find_first(min,max,&mut |payload|{
                    if *budget==0 {error=Some(FsError::NoSpace);return true;}
                    *budget-=1;
                    let Ok((extent,_))=ExtentItem::read_from_prefix(payload) else{
                        error=Some(FsError::Corrupt);return true;
                    };
                    let start=extent.start_block.get();
                    let count=u64::from(extent.block_count.get());
                    let Some(end)=start.checked_add(count) else{error=Some(FsError::Corrupt);return true;};
                    if count==0 || start<2 || end>blocks ||
                        ranges.range(..=start).next_back().is_some_and(|(_,e)|*e>start) ||
                        ranges.range(start..).next().is_some_and(|(s,_)|*s<end) {
                        error=Some(FsError::Corrupt);return true;
                    }
                    ranges.insert(start,end);
                    let Some(total)=usage.data_blocks.checked_add(count) else{
                        error=Some(FsError::NoSpace);return true;
                    };
                    usage.data_blocks=total;
                    usage.extent_items+=1;
                    false
                })?;
            },
            _=>return Err(FsError::Corrupt.into()),
        }
        if let Some(e)=error {return Err(e.into());}
    }
    if let Some(work)=reference_budget {
        // Legitimate internal hardlinks consume one data/inode charge and
        // one dirent charge per name. A link escaping the root is forbidden.
        if references.values().any(|(local,declared)|local!=declared) {
            return Err(FsError::ReadOnly.into());
        }
        let mut error=None;
        fs.find_first_keyed(Key::MIN,Key::MAX,&mut |key,payload|{
            if *work==0 {error=Some(FsError::NoSpace);return true;}
            *work-=1;
            if key.kind!=KIND_DIRENT {return false;}
            let Ok((entry,_))=DirentItem::read_from_prefix(payload) else {
                error=Some(FsError::Corrupt);return true;
            };
            let child=entry.child.get();
            let Some((remaining,_))=references.get_mut(&child) else{return false;};
            // Every descendant name must originate inside this tree.
            // Only the root's unique incoming name may be outside it.
            if (child!=root.ino && !seen.contains(&key.inode)) || *remaining==0 {
                error=Some(FsError::ReadOnly);return true;
            }
            *remaining-=1;
            false
        })?;
        if let Some(e)=error {return Err(e.into());}
        if references.values().any(|(remaining,_)|*remaining!=0) {
            return Err(FsError::Corrupt.into());
        }
    }
    Ok(usage)
}
impl OverlayMountTable {
    pub(crate) fn storage_usage<D:BlockDevice>(&self,fs:&mut Sosofs<D>,limit:usize)->Result<RootStorageUsage> {
        if fs.dirty {return Err(FsError::Io.into());}
        self.staged_storage_usage(fs,limit)
    }
    fn staged_storage_usage<D:BlockDevice>(&self,fs:&mut Sosofs<D>,limit:usize)->Result<RootStorageUsage> {
        if limit==0 {return Err(FsError::NoSpace.into());}
        let mut budget=limit;
        let mut usage=RootStorageUsage::default();
        let mut roots=alloc::collections::BTreeSet::new();
        for (_,t) in &self.mounts {
            if t.upper.read_only || !roots.insert(t.upper.ino) {continue;}
            usage.add(root_storage_usage(fs,t.upper,&mut budget)?)?;
        }
        Ok(usage)
    }
}

/// Physical tree blocks containing namespace metadata. Shared blocks
/// include any records outside the selected inode set (including host
/// metadata); internal nodes inherit the classification of their children.
#[derive(Clone,Copy,Debug,Default,PartialEq,Eq)]
pub struct MetadataBlockUsage {
    pub exclusive_leaf_blocks:u64,
    pub shared_leaf_blocks:u64,
    pub exclusive_internal_blocks:u64,
    pub shared_internal_blocks:u64,
}
impl OverlayMountTable {
    pub(crate) fn metadata_block_usage<D:BlockDevice>(&self,fs:&mut Sosofs<D>,limit:usize)->Result<MetadataBlockUsage> {
        use crate::layout::*;
        use zerocopy::FromBytes;
        if fs.dirty || fs.write_fenced {return Err(FsError::Io.into());}
        if limit==0 {return Err(FsError::NoSpace.into());}
        let mut budget=limit;
        let mut inodes=alloc::collections::BTreeSet::new();
        let mut pending=Vec::new();
        for (_,t) in &self.mounts {
            if !t.upper.read_only {pending.push(t.upper.ino);}
        }
        while let Some(ino)=pending.pop() {
            if !inodes.insert(ino) {continue;}
            budget=budget.checked_sub(1).ok_or(FsError::NoSpace)?;
            if fs.stat_inode(ino)?.file_type!=FT_DIR {continue;}
            let (min,max)=Key::range(ino,KIND_DIRENT);
            let mut error=None;
            fs.find_first(min,max,&mut |payload|{
                if budget==0 || pending.try_reserve(1).is_err() {error=Some(FsError::NoSpace);return true;}
                budget-=1;
                let Ok((entry,_))=DirentItem::read_from_prefix(payload) else {error=Some(FsError::Corrupt);return true;};
                pending.push(entry.child.get());
                false
            })?;
            if let Some(e)=error {return Err(e.into());}
        }
        fn visit<D:BlockDevice>(fs:&mut Sosofs<D>,block:u64,expected:Option<u8>,
            inodes:&alloc::collections::BTreeSet<u64>,seen:&mut alloc::collections::BTreeSet<u64>,
            budget:&mut usize,usage:&mut MetadataBlockUsage)->Result<(bool,bool)> {
            *budget=budget.checked_sub(1).ok_or(FsError::NoSpace)?;
            if block<2 || block>=fs.block_count() || !fs.bloque_en_uso(block) || !seen.insert(block) {
                return Err(FsError::Corrupt.into());
            }
            let node=fs.read_node(block)?;
            let (hdr,_)=NodeHeader::read_from_prefix(&node[..]).map_err(|_|FsError::Corrupt)?;
            if hdr.level>32 || expected.is_some_and(|level|level!=hdr.level) {return Err(FsError::Corrupt.into());}
            let count=usize::from(hdr.nkeys.get());
            let mut owned=false;
            let mut foreign=false;
            if hdr.level==0 {
                if count>LEAF_CAP {return Err(FsError::Corrupt.into());}
                for i in 0..count {
                    *budget=budget.checked_sub(1).ok_or(FsError::NoSpace)?;
                    let off=NODE_HEADER_SIZE+i*LEAF_ENTRY;
                    let (key,_)=DiskKey::read_from_prefix(&node[off..]).map_err(|_|FsError::Corrupt)?;
                    if inodes.contains(&key.key().inode) {owned=true;} else {foreign=true;}
                }
                if owned {if foreign {usage.shared_leaf_blocks+=1;} else {usage.exclusive_leaf_blocks+=1;}}
            } else {
                if count==0 || count>INT_CAP {return Err(FsError::Corrupt.into());}
                for i in 0..count {
                    let off=NODE_HEADER_SIZE+i*INT_ENTRY+DiskKey::SIZE;
                    let child=u64::from_le_bytes(node[off..off+8].try_into().map_err(|_|FsError::Corrupt)?);
                    let (a,b)=visit(fs,child,Some(hdr.level-1),inodes,seen,budget,usage)?;
                    owned|=a;foreign|=b;
                }
                if owned {if foreign {usage.shared_internal_blocks+=1;} else {usage.exclusive_internal_blocks+=1;}}
            }
            Ok((owned,foreign))
        }
        let mut usage=MetadataBlockUsage::default();
        let root=fs.tree_root;
        visit(fs,root,None,&inodes,&mut alloc::collections::BTreeSet::new(),&mut budget,&mut usage)?;
        Ok(usage)
    }
}

/// Scope an allocation budget to a single serialized filesystem operation.
/// The volume-wide ceiling remains authoritative when it is stricter.
pub(crate) fn with_transaction_limit<D:BlockDevice,T>(fs:&mut Sosofs<D>,limit:Option<u64>,
    operation:impl FnOnce(&mut Sosofs<D>)->Result<T>)->Result<T> {
    if fs.dirty || fs.write_fenced {return Err(FsError::Io.into());}
    let previous=fs.transaction_block_limit;
    fs.transaction_block_limit=match (previous,limit) {
        (Some(a),Some(b))=>Some(a.min(b)),
        (a,b)=>a.or(b),
    };
    fs.transaction_allocated=0;
    let result=operation(fs);
    if fs.dirty {fs.rollback();}
    fs.transaction_block_limit=previous;
    fs.transaction_allocated=0;
    result
}

fn shared_usage_within<D:BlockDevice>(fs:&mut Sosofs<D>,root:NamespaceRoot,limits:SharedVolumeLimits,
    reference_budget:&mut usize)->Result<()> {
    let mut budget=catalog_item_budget(fs);
    let usage=root_storage_usage_inner(fs,root,&mut budget,Some(reference_budget))?;
    let items=usage.inode_items.checked_add(usage.dirent_items)
        .and_then(|n|n.checked_add(usage.extent_items)).ok_or(FsError::NoSpace)?;
    if usage.logical_bytes>limits.logical_bytes || usage.data_blocks>limits.data_blocks ||
        items>limits.metadata_items {
        return Err(FsError::NoSpace.into());
    }
    Ok(())
}

/// Check each independently bounded shared root once, irrespective of how
/// many namespaces or aliases hold it. Restored entries remain enforced
/// even without leases. The root must remain an owned directory, and
/// configured roots must never become ancestors of one another.
fn check_shared_volume_limits<D:BlockDevice>(fs:&mut Sosofs<D>,tables:&[OverlayMountTable])->Result<()> {
    let mut roots=alloc::collections::BTreeMap::new();
    let mut entries=Vec::new();
    if let Some(policy)=&fs.shared_policy {
        entries.try_reserve_exact(policy.entries().len()).map_err(|_|FsError::NoSpace)?;
        entries.extend_from_slice(policy.entries());
    }
    let mut reference_budget=catalog_ancestry_budget(fs);
    for entry in &entries {
        let ino=entry.root_inode;
        if fs.stat_inode(ino)?.file_type!=FT_DIR ||
            fs.inode_permissions(ino)?.uid!=entry.owner_uid {
            return Err(AuthorizationError::Denied);
        }
        let ancestors=directory_ancestors(fs,ino)?;
        if ancestors.iter().skip(1).any(|ancestor|
            entries.binary_search_by_key(ancestor,|entry|entry.root_inode).is_ok()) {
            return Err(AuthorizationError::Denied);
        }
        roots.insert(ino,entry.limits);
        shared_usage_within(fs,NamespaceRoot{ino,read_only:false,quota_bytes:0},entry.limits,&mut reference_budget)?;
    }
    for table in tables {
        for (_,topology) in &table.mounts {
            let Some(limits)=topology.shared_limits else {continue;};
            if !topology.shared_volume {return Err(FsError::Corrupt.into());}
            if let Some(previous)=roots.insert(topology.upper.ino,limits) {
                if previous!=limits {return Err(AuthorizationError::Denied);}
                continue;
            }
            shared_usage_within(fs,topology.upper,limits,&mut reference_budget)?;
        }
    }
    Ok(())
}

/// Install the trusted registry only on a fresh, committed mount. The
/// caller must not expose the device if restoration fails.
pub(crate) fn restore_shared_policy<D:BlockDevice>(fs:&mut Sosofs<D>,policy:crate::shared_policy::SharedVolumePolicy)
    ->core::result::Result<(),FsError> {
    if fs.dirty || fs.write_fenced || fs.conversion.is_some() ||
        fs.shared_policy.is_some() || !fs.physical_limits.is_empty() {
        return Err(FsError::Corrupt);
    }
    fs.shared_policy=Some(policy);
    if let Err(e)=check_shared_volume_limits(fs,&[]) {
        fs.shared_policy=None;
        return Err(match e {AuthorizationError::Filesystem(e)=>e,_=>FsError::Corrupt});
    }
    Ok(())
}

/// Validate the staged tree before the alternate superblock is written.
pub(crate) fn check_physical_limits<D:BlockDevice>(fs:&mut Sosofs<D>)->core::result::Result<(),FsError> {
    let limits=core::mem::take(&mut fs.physical_limits);
    let result=(|| {
        let as_fs=|e|match e {AuthorizationError::Filesystem(e)=>e,_=>FsError::Corrupt};
        for table in &limits {
            if table.has_storage_limits() {
                let budget=catalog_item_budget(fs);
                let usage=table.staged_storage_usage(fs,budget).map_err(as_fs)?;
                table.check_usage(usage).map_err(as_fs)?;
            }
        }
        check_shared_volume_limits(fs,&limits).map_err(as_fs)?;
        Ok(())
    })();
    fs.physical_limits=limits;
    result
}

pub(crate) fn check_quota_admission<D: BlockDevice>(fs: &mut Sosofs<D>, scope: Option<NamespaceRoot>,
    extra: u64, new_entries: usize, max_entries: usize) -> Result<()> {
    use crate::layout::{Key, KIND_DIRENT, DirentItem};
    use zerocopy::FromBytes;
    let Some(scope) = scope else { return Ok(()); };
    if scope.quota_bytes == 0 { return Ok(()); }
    let ceiling = scope.quota_bytes.checked_sub(extra).ok_or(FsError::NoSpace)?;
    let mut budget = max_entries.checked_sub(new_entries).ok_or(FsError::NoSpace)?;
    let mut pending = alloc::vec![scope.ino];
    let mut seen = alloc::collections::BTreeSet::new();
    let mut total = 0u64;
    while let Some(ino) = pending.pop() {
        let st = fs.stat_inode(ino)?;
        if !seen.insert(ino) {
            if st.file_type == FT_DIR { return Err(FsError::Corrupt.into()); }
            continue;
        }
        match st.file_type {
            FT_FILE | FT_SYMLINK => {
                total = total.checked_add(st.size.get()).ok_or(FsError::NoSpace)?;
                if total > ceiling { return Err(FsError::NoSpace.into()); }
            }
            FT_DIR => {
                let (min, end) = Key::range(ino, KIND_DIRENT);
                let mut error = None;
                fs.find_first(min, end, &mut |payload| {
                    if budget == 0 || pending.try_reserve(1).is_err() {
                        error = Some(FsError::NoSpace);
                        return true;
                    }
                    budget -= 1;
                    let Ok((entry, _)) = DirentItem::read_from_prefix(payload) else {
                        error = Some(FsError::Corrupt);
                        return true;
                    };
                    if entry.name_len == 0 || usize::from(entry.name_len) > NAME_MAX {
                        error = Some(FsError::Corrupt);
                        return true;
                    }
                    pending.push(entry.child.get());
                    false
                })?;
                if let Some(e) = error { return Err(e.into()); }
            }
            _ => return Err(FsError::Corrupt.into()),
        }
    }
    Ok(())
}

pub struct AuthorizedV12<'a, 'id, D: BlockDevice> {
    fs: &'a mut Sosofs<D>,
    identity: Identity<'id>,
    umask: u16,
    root: u64,
    read_only: bool,
    quota_bytes: u64,
}
/// Working chunk for large descriptor writes. Retained name for API
/// compatibility; no longer a maximum request length.
pub const DESCRIPTOR_IO_MAX: usize = 256 * 1024;

impl<'a, 'id, D: BlockDevice> AuthorizedV12<'a, 'id, D> {
    pub(crate) fn new(fs: &'a mut Sosofs<D>, identity: Identity<'id>, umask: u16) -> Self {
        Self { fs, identity, umask, root: ROOT_INODE, read_only: false, quota_bytes: 0 }
    }
    pub(crate) fn namespace_root(fs: &mut Sosofs<D>, setup: Identity<'_>,
        host_root:&str, read_only:bool) -> Result<(NamespaceRoot,String)> {
        let mut host=AuthorizedV12::new(fs,setup,0o077);
        let (ino,canonical)=host.directory_identity(host_root)?;
        if ino==ROOT_INODE {return Err(AuthorizationError::Denied);}
        Ok((NamespaceRoot{ino,read_only,quota_bytes:0},canonical))
    }
    pub(crate) fn scoped(fs:&'a mut Sosofs<D>,identity:Identity<'id>,umask:u16,
        root:NamespaceRoot) -> Result<Self> {
        let mut view=Self{fs,identity,umask,root:root.ino,read_only:root.read_only,quota_bytes:root.quota_bytes};
        if view.fs.stat_inode(root.ino)?.file_type!=FT_DIR {return Err(AuthorizationError::Denied);}
        view.check(root.ino,Access::SEARCH)?;
        Ok(view)
    }
    pub(crate) fn confined_read_only(fs: &'a mut Sosofs<D>, setup: Identity<'_>,
        identity: Identity<'id>, host_root: &str) -> Result<Self> {
        let (root,_)=Self::namespace_root(&mut *fs,setup,host_root,true)?;
        Self::scoped(fs,identity,0o077,root)
    }
    fn scope(&self)->Option<NamespaceRoot> {
        (self.root!=ROOT_INODE).then_some(NamespaceRoot{ino:self.root,read_only:self.read_only,quota_bytes:self.quota_bytes})
    }
    fn check_scope(&mut self,ino:u64)->Result<()> {
        check_scope_inode(self.fs,self.root,ino)
    }
    fn require_writable(&self) -> Result<()> {
        if self.read_only { Err(AuthorizationError::Denied) } else { Ok(()) }
    }
    fn check(&mut self, ino: u64, access: Access) -> Result<()> {
        self.check_scope(ino)?;
        if access.0 & Access::WRITE.0 != 0 {
            if self.read_only {return Err(AuthorizationError::Denied);}
            self.fs.guard_image_write(ino)?;
        }
        if !permits(self.identity, self.fs.inode_permissions(ino)?, access) {
            return Err(AuthorizationError::Denied);
        }
        Ok(())
    }
    fn component(name: &str) -> Result<()> {
        if name==V12_WHITEOUT_DIR {return Err(AuthorizationError::Denied);}
        if name.is_empty() || name == "." || name == ".." || name.len() > NAME_MAX
            || name.contains('/') || name.as_bytes().contains(&0) {
            return Err(AuthorizationError::InvalidPath);
        }
        Ok(())
    }
    fn resolve(&mut self, path: &str) -> Result<u64> {
        self.resolve_with_ancestry(path).map(|(ino, _)| ino)
    }
    fn resolve_with_ancestry(&mut self, path: &str) -> Result<(u64, Vec<u64>)> {
        self.resolve_canonical(path).map(|(ino, parents, _)| (ino, parents))
    }
    // Keep actual traversed names and inodes together; do not normalize
    // away dot components before checking search permission.
    fn resolve_canonical(&mut self, path: &str) -> Result<(u64, Vec<u64>, Vec<String>)> {
        if !path.starts_with('/') || path.len() > 4096 || path.as_bytes().contains(&0) {
            return Err(AuthorizationError::InvalidPath);
        }
        if path == "/" { return Ok((self.root, alloc::vec![self.root], Vec::new())); }
        let mut pending = alloc::collections::VecDeque::new();
        for name in path[1..].split('/').filter(|name| !name.is_empty()) {
            if name != "." && name != ".." { Self::component(name)?; }
            pending.push_back(String::from(name));
        }
        if path.ends_with('/') { pending.push_back(String::from(".")); }
        let mut parents = alloc::vec![self.root];
        let mut names = Vec::new();
        let mut followed = 0usize;
        let mut steps = 0usize;
        while let Some(name) = pending.pop_front() {
            steps += 1;
            if steps > 4096 { return Err(AuthorizationError::InvalidPath); }
            let dir = *parents.last().ok_or(AuthorizationError::InvalidPath)?;
            if self.fs.stat_inode(dir)?.file_type != FT_DIR { return Err(AuthorizationError::Denied); }
            self.check(dir, Access::SEARCH)?;
            // Dot components from link targets must not bypass search rights.
            if name == "." { continue; }
            if name == ".." {
                if parents.len() == 1 { return Err(AuthorizationError::InvalidPath); }
                parents.pop();
                names.pop();
                continue;
            }
            Self::component(&name)?;
            let ino = self.fs.lookup(dir, &name)?;
            match self.fs.stat_inode(ino)?.file_type {
                FT_SYMLINK => {
                    // Validate the link's own metadata, but like POSIX do
                    // not treat its mode as authority over the target.
                    self.check_scope(ino)?;
                    self.fs.inode_permissions(ino)?;
                    followed += 1;
                    if followed > 40 { return Err(FsError::SymlinkLoop.into()); }
                    let target = self.fs.readlink(ino)?;
                    if target.is_empty() || target.len() > 4096 {
                        return Err(AuthorizationError::InvalidPath);
                    }
                    if target.starts_with('/') { parents.truncate(1); names.clear(); }
                    // Preserve trailing-directory semantics with a dot check.
                    if target.ends_with('/') { pending.push_front(String::from(".")); }
                    for part in target.split('/').rev().filter(|s| !s.is_empty()) {
                        if part != "." && part != ".." { Self::component(part)?; }
                        pending.push_front(String::from(part));
                    }
                    if pending.len() > 4096 || pending.iter().map(|p| p.len()+1).sum::<usize>() > 4096 {
                        return Err(AuthorizationError::InvalidPath);
                    }
                }
                FT_DIR => {
                    if parents.contains(&ino) { return Err(FsError::Corrupt.into()); }
                    self.check_scope(ino)?;
                    parents.push(ino);
                    names.push(name);
                }
                FT_FILE if pending.is_empty() => {
                    self.check_scope(ino)?;
                    names.push(name);
                    return Ok((ino, parents, names));
                },
                _ => return Err(AuthorizationError::Denied),
            }
        }
        let ino = parents.last().copied().ok_or(AuthorizationError::InvalidPath)?;
        Ok((ino, parents, names))
    }

    /// Canonical path for chdir. Search (not list/read) is sufficient.
    /// The kernel stores the path, not an unrestricted raw inode handle.
    pub fn directory_path(&mut self, path: &str) -> Result<String> {
        self.directory_identity(path).map(|(_, path)| path)
    }

    pub fn directory_identity(&mut self, path: &str) -> Result<(u64, String)> {
        let (ino, _, names) = self.resolve_canonical(path)?;
        if self.fs.stat_inode(ino)?.file_type != FT_DIR { return Err(FsError::NotADir.into()); }
        self.check(ino, Access::SEARCH)?;
        let result = alloc::format!("/{}", names.join("/"));
        if result.len() > 4096 { return Err(AuthorizationError::InvalidPath); }
        Ok((ino, result))
    }
    /// Recover a directory's canonical path after a rename, preserving
    /// identity instead of reopening whatever now occupies the old name.
    /// The parent comes from the in-memory index, the name from its entries.
    pub fn directory_path_for_inode(&mut self, ino: u64, hint: &str) -> Result<String> {
        use crate::layout::{Key, KIND_DIRENT, DirentItem};
        use zerocopy::FromBytes;
        if self.fs.stat_inode(ino)?.file_type != FT_DIR { return Err(FsError::NotADir.into()); }
        if let Ok((current, _, _)) = self.resolve_canonical(hint) {
            if current == ino { return self.directory_path(hint); }
        }
        let mut child = ino;
        let mut parts = Vec::new();
        let mut seen = alloc::collections::BTreeSet::new();
        while child != self.root {
            if !seen.insert(child) { return Err(FsError::Corrupt.into()); }
            let holder = match self.fs.parents_of(child)?[..] {
                [] => return Err(FsError::NotFound.into()),
                [holder] => holder,
                _ => return Err(FsError::Corrupt.into()),
            };
            let mut parent = None;
            let mut invalid = false;
            let (min, max) = Key::range(holder, KIND_DIRENT);
            self.fs.find_first_keyed(min, max, &mut |key, payload| {
                let Ok((entry, _)) = DirentItem::read_from_prefix(payload) else { invalid = true; return true; };
                if entry.child.get() != child { return false; }
                if entry.name_len == 0 || usize::from(entry.name_len) > NAME_MAX { invalid = true; return true; }
                let Ok(name) = core::str::from_utf8(entry.name_bytes()) else { invalid = true; return true; };
                if Self::component(name).is_err() { invalid = true; return true; }
                parent = Some((key.inode, String::from(name)));
                true
            })?;
            if invalid { return Err(FsError::Corrupt.into()); }
            let (dir, name) = parent.ok_or(FsError::NotFound)?;
            if self.fs.stat_inode(dir)?.file_type != FT_DIR { return Err(FsError::Corrupt.into()); }
            parts.push(name);
            child = dir;
        }
        parts.reverse();
        let path = alloc::format!("/{}", parts.join("/"));
        let (resolved, _, _) = self.resolve_canonical(&path)?;
        if resolved != ino { return Err(FsError::Corrupt.into()); }
        self.directory_path(&path)
    }

    fn parent<'p>(&mut self, path: &'p str) -> Result<(u64, &'p str)> {
        self.parent_with_ancestry(path).map(|(ino, name, _)| (ino, name))
    }
    fn parent_with_ancestry<'p>(&mut self, path: &'p str) -> Result<(u64, &'p str, Vec<u64>)> {
        self.require_writable()?;
        if !path.starts_with('/') || path.len() > 4096 { return Err(AuthorizationError::InvalidPath); }
        let (prefix, name) = path.rsplit_once('/').ok_or(AuthorizationError::InvalidPath)?;
        Self::component(name)?;
        let (ino, ancestry) = self.resolve_with_ancestry(if prefix.is_empty() { "/" } else { prefix })?;
        if self.fs.stat_inode(ino)?.file_type != FT_DIR { return Err(AuthorizationError::Denied); }
        self.check(ino, Access::CHANGE_DIRECTORY)?;
        Ok((ino, name, ancestry))
    }
    /// Protect live root identities and their ancestors against removal
    /// or relocation. Check the actual final dirent, not a symlink target.
    /// The caller must retain its live-root registry lock and the volume
    /// lock until the subsequent rename/remove transaction has finished.
    pub fn directory_change_conflicts(&mut self, path: &str, allow_missing: bool,
        protected: &[NamespaceRoot]) -> Result<bool> {
        if protected.is_empty() { return Ok(false); }
        let (parent, name) = self.parent(path)?;
        let ino = match self.fs.lookup(parent, name) {
            Ok(ino) => ino,
            Err(FsError::NotFound) if allow_missing => return Ok(false),
            Err(e) => return Err(e.into()),
        };
        self.check_scope(ino)?;
        if self.fs.stat_inode(ino)?.file_type != FT_DIR { return Ok(false); }
        for root in protected {
            if root_ancestors(self.fs, root.ino)?.contains(&ino) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Open a regular file while holding the same filesystem borrow as
    /// path resolution. The returned handle cannot outlive this view or
    /// be transferred to a different filesystem or identity.
    pub fn open_file<'h>(&'h mut self, path: &str, mode: FileAccess)
        -> Result<AuthorizedFile<'h, 'id, D>> {
        if matches!(mode, FileAccess::Write | FileAccess::WritePositioned | FileAccess::ReadWrite | FileAccess::ReadWriteAppend) { self.require_writable()?; }
        let ino = self.resolve(path)?;
        if mode == FileAccess::Directory || self.fs.stat_inode(ino)?.file_type != FT_FILE { return Err(AuthorizationError::Denied); }
        self.check(ino, mode.required())?;
        let scope=self.scope();
        Ok(AuthorizedFile { fs: &mut *self.fs, ino, identity: self.identity, mode, scope, transaction_limit:None })
    }

    /// Reject a final symlink before open, without requiring read access
    /// on the final inode (e.g. write-only open). Intermediate links remain
    /// subject to the normal scoped resolver. Caller retains the volume lock
    /// until open/create/truncate completes.
    pub fn reject_final_symlink(&mut self, path: &str, allow_missing: bool) -> Result<()> {
        if !path.starts_with('/') || path.len() > 4096 || path.as_bytes().contains(&0) {
            return Err(AuthorizationError::InvalidPath);
        }
        let (prefix, name) = path.rsplit_once('/').ok_or(AuthorizationError::InvalidPath)?;
        // Trailing slash and dot components require directory traversal;
        // the link, if any, is not the final path component in that case.
        if name.is_empty() || name == "." || name == ".." {
            self.resolve(path)?;
            return Ok(());
        }
        Self::component(name)?;
        let dir = self.resolve(if prefix.is_empty() { "/" } else { prefix })?;
        if self.fs.stat_inode(dir)?.file_type != FT_DIR { return Err(FsError::NotADir.into()); }
        self.check(dir, Access::SEARCH)?;
        let ino = match self.fs.lookup(dir, name) {
            Ok(ino) => ino,
            Err(FsError::NotFound) if allow_missing => return Ok(()),
            Err(e) => return Err(e.into()),
        };
        self.check_scope(ino)?;
        self.fs.inode_permissions(ino)?;
        if self.fs.stat_inode(ino)?.file_type == FT_SYMLINK { return Err(FsError::SymlinkLoop.into()); }
        Ok(())
    }

    /// Check only the requested access bits against the authenticated
    /// identity, including F_OK (zero). Traversal and scope are checked
    /// even when the caller requests no final-inode permission.
    pub fn check_access(&mut self, path: &str, mode: u8) -> Result<()> {
        if mode & !7 != 0 { return Err(AuthorizationError::InvalidPath); }
        let ino = self.resolve(path)?;
        self.check(ino, Access(mode))
    }

    pub fn read(&mut self, path: &str) -> Result<Vec<u8>> {
        let ino = self.resolve(path)?;
        self.check(ino, Access::READ)?;
        Ok(self.fs.read_file(ino)?)
    }
    /// Driver blobs, not arbitrary privileged reads. The candidate accepts
    /// only regular, root-owned firmware under a literal protected tree.
    /// No intermediate or final symlink and no hardlink alias is followed.
    pub fn read_service_firmware(&mut self,path:&str)->Result<Vec<u8>> {
        const MAX:usize=64*1024*1024;
        if self.root!=ROOT_INODE || self.identity.uid!=0 || path.len()>4096 {
            return Err(AuthorizationError::Denied);
        }
        let rest=path.strip_prefix("/lib/firmware/").ok_or(AuthorizationError::InvalidPath)?;
        if rest.is_empty() || rest.split('/').any(|p|matches!(p,""|"."|"..") || p.as_bytes().contains(&0)) {
            return Err(AuthorizationError::InvalidPath);
        }
        let mut current=String::new();
        let mut components=path[1..].split('/').peekable();
        while let Some(part)=components.next(){
            current.push('/');
            current.push_str(part);
            let (ino,st,p)=self.path_metadata(&current,false)?;
            if p.uid!=0 || p.mode&0o022!=0 {
                return Err(AuthorizationError::Denied);
            }
            if components.peek().is_some() {
                if st.file_type!=FT_DIR {return Err(AuthorizationError::Denied);}
                continue;
            }
            if st.file_type!=FT_FILE || st.nlink()!=1 || p.mode&0o004==0 {
                return Err(AuthorizationError::Denied);
            }
            self.check(ino,Access::READ)?;
            let size=usize::try_from(st.size.get()).map_err(|_| FsError::NoSpace)?;
            if size==0 || size>MAX {return Err(FsError::NoSpace.into());}
            let mut out=Vec::new();
            out.try_reserve_exact(size).map_err(|_|FsError::NoSpace)?;
            out.resize(size,0);
            self.fs.read_file_range(ino,0,size,&mut out)?;
            return Ok(out);
        }
        Err(AuthorizationError::InvalidPath)
    }

    /// Trusted offline/early-boot OTA inventory access. Walk every
    /// component without following symlinks; never return a raw inode to
    /// the caller. Missing names are distinguishable from denied paths.
    fn ota_history_inode(&mut self, path: &str) -> Result<Option<(u64, crate::layout::InodeItem)>> {
        if !(path == "/var/lib/soso-update" || path.starts_with("/var/lib/soso-update/")) {
            return Err(AuthorizationError::Denied);
        }
        self.ota_literal_inode(path)
    }

    fn ota_literal_inode(&mut self, path: &str) -> Result<Option<(u64, crate::layout::InodeItem)>> {
        if self.root != ROOT_INODE || self.identity.uid != 0 || path.len() > 4096
            || !path.starts_with('/') || path.len() < 2 || path.contains('\\')
            || path[1..].split('/').any(|p| matches!(p, "" | "." | "..") || p.chars().any(char::is_control))
        { return Err(AuthorizationError::Denied); }
        let mut current = String::new();
        let mut components = path[1..].split('/').peekable();
        while let Some(part) = components.next() {
            current.push('/');
            current.push_str(part);
            let (ino, st, p) = match self.path_metadata(&current, false) {
                Ok(v) => v,
                Err(AuthorizationError::Filesystem(FsError::NotFound)) => return Ok(None),
                Err(e) => return Err(e),
            };
            if p.uid != 0 || p.mode & 0o022 != 0 { return Err(AuthorizationError::Denied); }
            if components.peek().is_some() {
                if st.file_type != FT_DIR { return Err(AuthorizationError::Denied); }
            } else {
                return Ok(Some((ino, st)));
            }
        }
        Err(AuthorizationError::Denied)
    }

    pub fn ota_history_list(&mut self) -> Result<Vec<String>> {
        let Some((ino, st)) = self.ota_history_inode("/var/lib/soso-update")? else {
            return Ok(Vec::new());
        };
        if st.file_type != FT_DIR { return Err(AuthorizationError::Denied); }
        self.check(ino, Access::LIST_DIRECTORY)?;
        let names = self.fs.read_dir(ino)?;
        let mut out = Vec::new();
        for (name, _) in names {
            let path = alloc::format!("/var/lib/soso-update/{name}");
            let Some((_, child)) = self.ota_history_inode(&path)? else {
                return Err(FsError::Corrupt.into());
            };
            if child.file_type != FT_DIR { return Err(AuthorizationError::Denied); }
            out.push(name);
        }
        Ok(out)
    }

    pub fn ota_history_read(&mut self, path: &str, max: usize) -> Result<Option<Vec<u8>>> {
        let Some((ino, st)) = self.ota_history_inode(path)? else { return Ok(None); };
        self.ota_read_literal(ino, st, max).map(Some)
    }

    /// Early recovery evidence only: read a literal managed-root path
    /// without following aliases, bounded by max. No write
    /// authority and no access to the transaction's own inventory.
    pub fn ota_active_read(&mut self, relative: &str, max: usize) -> Result<Option<Vec<u8>>> {
        if relative.is_empty() || relative.starts_with('/') || relative.len() > 4000
            || relative == "var/lib/soso-update" || relative.starts_with("var/lib/soso-update/")
            || relative == "models" || relative.starts_with("models/") {
            return Err(AuthorizationError::Denied);
        }
        let path = alloc::format!("/{relative}");
        let Some((ino, st)) = self.ota_literal_inode(&path)? else { return Ok(None); };
        self.ota_read_literal(ino, st, max).map(Some)
    }

    /// Replace contents of a literal existing file; preserve its inode,
    /// ownership, mode and other metadata. No file creation or deletion.
    /// The caller must hold the exclusive native OTA operation borrow.
    pub fn ota_replace_existing(&mut self, relative:&str, data:&[u8],mtime:u64)->Result<()> {
        self.require_writable()?;
        if relative.is_empty() || relative.starts_with('/') || relative.len()>4000
            || relative=="var/lib/soso-update" || relative.starts_with("var/lib/soso-update/")
            || relative=="var/lib/soso-v12-ota-guest"
            || relative=="models" || relative.starts_with("models/") {
            return Err(AuthorizationError::Denied);
        }
        let path=alloc::format!("/{relative}");
        let (ino,st)=self.ota_literal_inode(&path)?.ok_or(FsError::NotFound)?;
        if st.file_type!=FT_FILE || st.nlink()!=1 {return Err(AuthorizationError::Denied);}
        self.check(ino,Access::WRITE)?;
        let scope=self.scope();
        check_quota_growth(self.fs,scope,(data.len() as u64).saturating_sub(st.size.get()))?;
        Ok(self.fs.replace_contents(ino,data,mtime)?)
    }

    /// Narrow metadata-aware OTA lookup. The parent must exist and every
    /// component must be a literal trusted directory. The final inode must
    /// be one unaliased regular file with representable metadata.
    fn offline_ota_parent(&mut self,relative:&str)->Result<(u64,String)> {
        if self.root!=ROOT_INODE || self.identity.uid!=0
            || relative.is_empty() || relative.len()>4000
            || relative.starts_with('/') || relative.contains('\\')
            || relative.split('/').any(|p| p.trim()!=p
                || p.chars().any(char::is_control) || Self::component(p).is_err())
            || !["bin/","lib/","etc/"].iter().any(|prefix|relative.starts_with(*prefix)) {
            return Err(AuthorizationError::Denied);
        }
        let (parent,name)=relative.rsplit_once('/').ok_or(AuthorizationError::Denied)?;
        let parent=alloc::format!("/{parent}");
        let (ino,st)=self.ota_literal_inode(&parent)?.ok_or(FsError::NotFound)?;
        if st.file_type!=FT_DIR {return Err(AuthorizationError::Denied);}
        self.check(ino,Access::SEARCH)?;
        Ok((ino,String::from(name)))
    }

    /// One unaliased regular file with representable metadata, or absent.
    fn ota_managed_file(&mut self,parent:u64,name:&str)->Result<Option<(u64,OtaFileStat)>> {
        let ino=match self.fs.lookup(parent,name) {
            Ok(ino)=>ino,
            Err(FsError::NotFound)=>return Ok(None),
            Err(e)=>return Err(e.into()),
        };
        let st=self.fs.stat_inode(ino)?;
        let permissions=self.fs.inode_permissions(ino)?;
        if st.file_type!=FT_FILE || st.nlink()!=1 || permissions.mode&!0o777!=0 {
            return Err(AuthorizationError::Denied);
        }
        Ok(Some((ino,OtaFileStat{size:st.size.get(),permissions,mtime:st.mtime.get()})))
    }

    fn offline_ota_snapshot(&mut self,parent:u64,name:&str,max:usize)
        ->Result<Option<(u64,OtaFileImage)>> {
        let Some((ino,st))=self.ota_managed_file(parent,name)? else {return Ok(None);};
        let size=usize::try_from(st.size).map_err(|_|FsError::NoSpace)?;
        if size>max {return Err(FsError::NoSpace.into());}
        let mut data=Vec::new();
        data.try_reserve_exact(size).map_err(|_|FsError::NoSpace)?;
        data.resize(size,0);
        self.fs.read_file_range(ino,0,size,&mut data)?;
        Ok(Some((ino,OtaFileImage{data,permissions:st.permissions,mtime:st.mtime})))
    }

    /// Feed a whole file to sink in bounded chunks, never holding it in RAM.
    fn ota_stream(&mut self,ino:u64,size:u64,max:u64,sink:&mut dyn FnMut(&[u8]))->Result<()> {
        const CHUNK:usize=1024*1024;
        if size>max {return Err(FsError::NoSpace.into());}
        let size=usize::try_from(size).map_err(|_|FsError::NoSpace)?;
        let mut buf=Vec::new();
        buf.try_reserve_exact(size.min(CHUNK)).map_err(|_|FsError::NoSpace)?;
        buf.resize(size.min(CHUNK),0);
        let mut offset=0;
        while offset<size {
            let len=(size-offset).min(CHUNK);
            self.fs.read_file_range(ino,offset,len,&mut buf[..len])?;
            sink(&buf[..len]);
            offset+=len;
        }
        Ok(())
    }

    /// Streaming counterpart of ota_active_file_image, without its size cap.
    pub fn ota_active_file_stream(&mut self,relative:&str,max:u64,sink:&mut dyn FnMut(&[u8]))
        ->Result<Option<OtaFileStat>> {
        let (parent,name)=self.offline_ota_parent(relative)?;
        let Some((ino,st))=self.ota_managed_file(parent,&name)? else {return Ok(None);};
        self.ota_stream(ino,st.size,max,sink)?;
        Ok(Some(st))
    }

    /// Streaming counterpart of ota_history_read; false means absent.
    pub fn ota_history_stream(&mut self,path:&str,max:u64,sink:&mut dyn FnMut(&[u8]))->Result<bool> {
        let Some((ino,st))=self.ota_history_inode(path)? else {return Ok(false);};
        if st.file_type!=FT_FILE || st.nlink()!=1 {return Err(AuthorizationError::Denied);}
        self.check(ino,Access::READ)?;
        self.ota_stream(ino,st.size.get(),max,sink)?;
        Ok(true)
    }

    /// Publish a managed file from a retained copy under the operation
    /// directory, or remove it, in one CoW generation. The caller has just
    /// measured the active file under this same exclusive borrow; expected
    /// is that measurement's stat. verify sees the copied chunks and then
    /// None, and must accept for anything to be published.
    pub fn ota_publish_file_from(&mut self,relative:&str,expected:Option<OtaFileStat>,
        target:Option<(&str,OtaFileStat)>,verify:&mut dyn FnMut(Option<&[u8]>)->bool)->Result<()> {
        self.require_writable()?;
        let (parent,name)=self.offline_ota_parent(relative)?;
        self.check(parent,Access::CHANGE_DIRECTORY)?;
        if relative=="etc/soso-release" && (expected.is_none() || target.is_none()) {
            return Err(AuthorizationError::Denied);
        }
        let current=self.ota_managed_file(parent,&name)?;
        if current.map(|(_,st)|st)!=expected {return Err(AuthorizationError::Denied);}
        let Some((source,want))=target else {
            return match current {Some(_)=>Ok(self.fs.unlink(parent,&name)?),None=>Ok(())};
        };
        let p=want.permissions;
        if p.uid==u32::MAX || p.gid==u32::MAX || p.mode&!0o777!=0 {
            return Err(AuthorizationError::Denied);
        }
        let (from,st)=self.ota_history_inode(source)?.ok_or(FsError::NotFound)?;
        if st.file_type!=FT_FILE || st.nlink()!=1 || st.size.get()!=want.size {
            return Err(AuthorizationError::Denied);
        }
        self.check(from,Access::READ)?;
        let dest=match &current {Some((ino,_))=>Ok(*ino),None=>Err((parent,name.as_str()))};
        Ok(self.fs.publish_from_inode(from,dest,want.mtime,p,verify)?)
    }

    pub fn ota_active_file_image(&mut self,relative:&str,max:usize)
        ->Result<Option<OtaFileImage>> {
        let (parent,name)=self.offline_ota_parent(relative)?;
        Ok(self.offline_ota_snapshot(parent,&name,max)?.map(|(_,image)|image))
    }

    #[cfg(feature = "std")]
    pub(crate) fn offline_ota_file_image(&mut self,relative:&str,max:usize)
        ->Result<Option<crate::migration::OfflineFileImage>> {
        Ok(self.ota_active_file_image(relative,max)?.map(|i|
            crate::migration::OfflineFileImage{data:i.data,permissions:i.permissions,mtime:i.mtime}))
    }

    /// Only alternating native journal files under a canonical operation
    /// directory. Every parent must already exist and be literal/root-owned.
    pub fn ota_save_journal_copy(&mut self,path:&str,data:&[u8],mtime:u64)->Result<()> {
        self.require_writable()?;
        let relative=path.strip_prefix("/var/lib/soso-update/").ok_or(AuthorizationError::Denied)?;
        let (id,filename)=relative.split_once('/').ok_or(AuthorizationError::Denied)?;
        if id.len()!=16 || !id.bytes().all(|b|b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            || !matches!(filename,"diario.0"|"diario.1") {
            return Err(AuthorizationError::Denied);
        }
        let parent=alloc::format!("/var/lib/soso-update/{id}");
        let (_,st)=self.ota_history_inode(&parent)?.ok_or(FsError::NotFound)?;
        if st.file_type!=FT_DIR {return Err(AuthorizationError::Denied);}
        if let Some((ino,st))=self.ota_history_inode(path)? {
            if st.file_type!=FT_FILE || st.nlink()!=1 {return Err(AuthorizationError::Denied);}
            self.check(ino,Access::WRITE)?;
            let scope=self.scope();
            check_quota_growth(self.fs,scope,(data.len() as u64).saturating_sub(st.size.get()))?;
            Ok(self.fs.replace_contents(ino,data,mtime)?)
        } else {
            self.create(path,data,mtime,0o600,false)
        }
    }

    /// One-shot native trial receipt. Never replace or truncate a prior
    /// receipt, even if it is malformed. The parent must already exist.
    pub fn ota_create_trial_attempt(&mut self,path:&str,data:&[u8],mtime:u64)->Result<()> {
        self.require_writable()?;
        let relative=path.strip_prefix("/var/lib/soso-update/").ok_or(AuthorizationError::Denied)?;
        let (id,filename)=relative.split_once('/').ok_or(AuthorizationError::Denied)?;
        if id.len()!=16 || !id.bytes().all(|b|b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            || filename!="trial-attempt.rec" || data.is_empty() || data.len()>512 {
            return Err(AuthorizationError::Denied);
        }
        let parent=alloc::format!("/var/lib/soso-update/{id}");
        let (_,st)=self.ota_history_inode(&parent)?.ok_or(FsError::NotFound)?;
        if st.file_type!=FT_DIR || self.ota_history_inode(path)?.is_some() {
            return Err(AuthorizationError::Denied);
        }
        self.create(path,data,mtime,0o600,false)
    }

    fn ota_read_literal(&mut self, ino: u64, st: crate::layout::InodeItem, max: usize) -> Result<Vec<u8>> {
        if st.file_type != FT_FILE || st.nlink() != 1 { return Err(AuthorizationError::Denied); }
        self.check(ino, Access::READ)?;
        let size = usize::try_from(st.size.get()).map_err(|_| FsError::NoSpace)?;
        if size > max { return Err(FsError::NoSpace.into()); }
        let mut out = Vec::new();
        out.try_reserve_exact(size).map_err(|_| FsError::NoSpace)?;
        out.resize(size, 0);
        self.fs.read_file_range(ino, 0, size, &mut out)?;
        Ok(out)
    }

    /// First `max` bytes of a file. The bound leaves room for the authorized
    /// ML-DSA-65 keys (eight of 1952 bytes), the largest thing read this way.
    pub fn read_prefix(&mut self, path: &str, max: usize) -> Result<Vec<u8>> {
        if max > 16 * 1024 { return Err(AuthorizationError::InvalidPath); }
        let ino = self.resolve(path)?;
        self.check(ino, Access::READ)?;
        let st = self.fs.stat_inode(ino)?;
        if st.file_type != FT_FILE { return Err(AuthorizationError::Denied); }
        let len = st.size.get().min(max as u64) as usize;
        let mut bytes = alloc::vec![0; len];
        self.fs.read_file_range(ino, 0, len, &mut bytes)?;
        Ok(bytes)
    }
    pub fn list(&mut self, path: &str) -> Result<Vec<(String, u64)>> {
        let ino = self.resolve(path)?;
        self.check(ino, Access::LIST_DIRECTORY)?;
        let mut names=self.fs.read_dir(ino)?;
        names.retain(|(name,_)|name!=V12_WHITEOUT_DIR);
        Ok(names)
    }
    /// Resolve, authorize and copy an entire executable under one borrow.
    /// No raw inode escapes to lazy paging or the legacy VFS.
    pub fn load_executable(&mut self, path: &str) -> Result<Vec<u8>> {
        let ino = self.resolve(path)?;
        let st = self.fs.stat_inode(ino)?;
        if st.file_type != FT_FILE { return Err(AuthorizationError::Denied); }
        self.check(ino, Access::READ.union(Access::EXECUTE))?;
        let size = usize::try_from(st.size.get()).map_err(|_| AuthorizationError::InvalidPath)?;
        if size == 0 || size > 16 * 1024 * 1024 { return Err(AuthorizationError::InvalidPath); }
        let mut bytes = Vec::new();
        bytes.try_reserve_exact(size).map_err(|_| FsError::NoSpace)?;
        bytes.resize(size, 0);
        self.fs.read_file_range(ino, 0, size, &mut bytes)?;
        Ok(bytes)
    }

    pub fn executable(&mut self, path: &str) -> Result<()> {
        let ino = self.resolve(path)?;
        if self.fs.stat_inode(ino)?.file_type != FT_FILE { return Err(AuthorizationError::Denied); }
        self.check(ino, Access::EXECUTE)
    }
    /// Replace a regular file without following its final symlink or
    /// modifying other names through a hardlink. Existing ownership and
    /// mode are preserved; new files use the caller's creation policy.
    /// Bounded native log append. Validate every ancestor and historical
    /// entry without following final links, under the same volume lock.
    /// No arbitrary kernel-selected path or raw inode is returned.
    /// Rotation is a sequence of individually atomic namespace updates;
    /// after a cut, missing historical entries are allowed.
    pub fn append_private_log(&mut self, name:&str, data:&[u8], mtime:u64)
        -> Result<(u64,bool)> {
        const MAX:u64=1024*1024;
        if self.root!=ROOT_INODE || self.identity.uid!=0 || data.len()>4096
            || !matches!(name,"kernel.log"|"aplicaciones.log"|"actualizaciones.log") {
            return Err(AuthorizationError::Denied);
        }
        self.require_writable()?;
        for dir in ["/var","/var/log"] {
            match self.path_metadata(dir,false) {
                Ok((_,st,p)) if st.file_type==FT_DIR && p.uid==0 && p.mode&0o022==0 => {},
                Err(AuthorizationError::Filesystem(FsError::NotFound)) =>
                    self.create(dir,&[],mtime,0o700,true)?,
                Ok(_)=>return Err(AuthorizationError::Denied),
                Err(e)=>return Err(e),
            }
        }
        let paths=[alloc::format!("/var/log/{name}"),
            alloc::format!("/var/log/{name}.1"),alloc::format!("/var/log/{name}.2"),
            alloc::format!("/var/log/{name}.3")];
        let mut sizes=[None;4];
        // Inspect all entries before changing any of them. Reject aliasing,
        // symlinks, non-root ownership and group/other writable targets.
        for (i,path) in paths.iter().enumerate() {
            match self.path_metadata(path,false) {
                Ok((_,st,p)) if st.file_type==FT_FILE && st.nlink()==1
                    && p.uid==0 && p.mode&0o022==0 => {sizes[i]=Some(st.size.get());},
                Err(AuthorizationError::Filesystem(FsError::NotFound))=>{},
                Ok(_)=>return Err(AuthorizationError::Denied),
                Err(e)=>return Err(e),
            }
        }
        for (i,path) in paths.iter().enumerate() {
            if sizes[i].is_some() && self.path_metadata(path,false)?.2.mode!=0o600 {
                self.chmod(path,0o600)?;
            }
        }
        let old=sizes[0].unwrap_or(0);
        let rotate=!data.is_empty() && old.saturating_add(data.len() as u64)>MAX;
        if rotate {
            if sizes[3].is_some(){self.unlink_file(&paths[3])?;}
            for i in (0..3).rev() {
                if sizes[i].is_some(){self.rename_replace_file(&paths[i],&paths[i+1],mtime)?;}
            }
        }
        if rotate || sizes[0].is_none() {
            self.create(&paths[0],data,mtime,0o600,false)?;
        } else if !data.is_empty() {
            self.open_file(&paths[0],FileAccess::Write)?.append(data,mtime)?;
        }
        Ok(((if rotate {0} else {old})+data.len() as u64,rotate))
    }

    pub fn replace_or_create_regular(&mut self,path:&str,data:&[u8],mtime:u64,mode:u16)->Result<()> {
        self.require_writable()?;
        match self.path_metadata(path,false) {
            Ok((_,st,_))=>{
                if st.file_type!=FT_FILE || st.nlink()!=1 {return Err(AuthorizationError::Denied);}
                self.replace(path,data,mtime)
            },
            Err(AuthorizationError::Filesystem(FsError::NotFound))=>self.create(path,data,mtime,mode,false),
            Err(e)=>Err(e),
        }
    }

    pub fn replace(&mut self, path: &str, data: &[u8], mtime: u64) -> Result<()> {
        self.require_writable()?;
        let ino = self.resolve(path)?;
        self.check(ino, Access::WRITE)?;
        let old = self.fs.stat_inode(ino)?.size.get();
        let scope = self.scope();
        check_quota_growth(self.fs, scope, (data.len() as u64).saturating_sub(old))?;
        Ok(self.fs.replace_contents(ino, data, mtime)?)
    }
    pub fn create(&mut self, path: &str, data: &[u8], mtime: u64, mode: u16, directory: bool) -> Result<()> {
        let (parent, name) = self.parent(path)?;
        let perms = creation_permissions(self.identity, self.fs.inode_permissions(parent)?,
            mode, self.umask, directory).ok_or(AuthorizationError::Denied)?;
        let scope = self.scope();
        if scope.is_some_and(|s| s.quota_bytes != 0) {
            match self.fs.lookup(parent, name) {
                Ok(_) => return Err(FsError::Exists.into()),
                Err(FsError::NotFound) => {},
                Err(e) => return Err(e.into()),
            }
        }
        check_quota_new_entry(self.fs, scope, if directory { 0 } else { data.len() as u64 })?;
        self.fs.create_owned(parent, name, data, mtime, perms, directory)?;
        Ok(())
    }
    /// Only owners can create hardlinks, even if a different user can
    /// read the source. Never create directory hardlinks or replace names.
    pub fn link_file(&mut self, old: &str, new: &str) -> Result<()> {
        let ino = self.resolve(old)?;
        self.check_scope(ino)?;
        if self.fs.stat_inode(ino)?.file_type != FT_FILE
            || self.fs.inode_permissions(ino)?.uid != self.identity.uid {
            return Err(AuthorizationError::Denied);
        }
        let (parent, name) = self.parent(new)?;
        match self.fs.lookup(parent, name) {
            Err(FsError::NotFound) => {},
            Ok(_) => return Err(FsError::Exists.into()),
            Err(e) => return Err(e.into()),
        }
        let scope = self.scope();
        check_quota_new_entry(self.fs, scope, 0)?;
        Ok(self.fs.link(ino, parent, name)?)
    }

    /// Link ownership is derived from the creator. Link mode is not used
    /// to authorize access to the target, which may not exist yet.
    pub fn symlink(&mut self, path: &str, target: &str, mtime: u64) -> Result<()> {
        let (parent, name) = self.parent(path)?;
        let mut perms = creation_permissions(self.identity, self.fs.inode_permissions(parent)?,
            0o666, self.umask, false).ok_or(AuthorizationError::Denied)?;
        perms.mode = 0o777;
        let scope = self.scope();
        if scope.is_some_and(|s| s.quota_bytes != 0) {
            match self.fs.lookup(parent, name) {
                Ok(_) => return Err(FsError::Exists.into()),
                Err(FsError::NotFound) => {},
                Err(e) => return Err(e.into()),
            }
        }
        check_quota_new_entry(self.fs, scope, target.len() as u64)?;
        self.fs.symlink_owned(parent, name, target, mtime, perms)?;
        Ok(())
    }

    /// Read the link itself, not the target; only directory search is needed.
    /// Conservative stat policy: traverse directories with search rights
    /// and require read permission on the final inode. Never follow final
    /// symlink for lstat; the raw inode remains internal to this volume.
    pub fn path_metadata(&mut self, path: &str, follow: bool)
        -> Result<(u64, crate::layout::InodeItem, InodePermissions)> {
        let ino = if follow || path == "/" { self.resolve(path)? } else {
            if !path.starts_with('/') || path.len() > 4096 { return Err(AuthorizationError::InvalidPath); }
            let (prefix, name) = path.rsplit_once('/').ok_or(AuthorizationError::InvalidPath)?;
            Self::component(name)?;
            let dir = self.resolve(if prefix.is_empty() { "/" } else { prefix })?;
            if self.fs.stat_inode(dir)?.file_type != FT_DIR { return Err(AuthorizationError::Denied); }
            self.check(dir, Access::SEARCH)?;
            self.fs.lookup(dir, name)?
        };
        self.check(ino, Access::READ)?;
        Ok((ino, self.fs.stat_inode(ino)?, self.fs.inode_permissions(ino)?))
    }

    pub fn readlink(&mut self, path: &str) -> Result<String> {
        if !path.starts_with('/') || path.len() > 4096 { return Err(AuthorizationError::InvalidPath); }
        let (prefix, name) = path.rsplit_once('/').ok_or(AuthorizationError::InvalidPath)?;
        Self::component(name)?;
        let dir = self.resolve(if prefix.is_empty() { "/" } else { prefix })?;
        if self.fs.stat_inode(dir)?.file_type != FT_DIR { return Err(AuthorizationError::Denied); }
        self.check(dir, Access::SEARCH)?;
        let ino = self.fs.lookup(dir, name)?;
        self.check_scope(ino)?;
        self.fs.inode_permissions(ino)?;
        Ok(self.fs.readlink(ino)?)
    }

    pub fn unlink_file(&mut self, path: &str) -> Result<()> {
        let (parent, name) = self.parent(path)?;
        let ino = self.fs.lookup(parent, name)?;
        self.check_scope(ino)?;
        if !matches!(self.fs.stat_inode(ino)?.file_type, FT_FILE | FT_SYMLINK)
            || !permits_remove(self.identity, self.fs.inode_permissions(parent)?, self.fs.inode_permissions(ino)?) {
            return Err(AuthorizationError::Denied);
        }
        Ok(self.fs.unlink(parent, name)?)
    }
    /// Native unlink historically accepts empty directories as well as
    /// files. Keep that contract without following the final symlink.
    pub fn remove_entry(&mut self, path: &str) -> Result<()> {
        let (parent, name) = self.parent(path)?;
        let ino = self.fs.lookup(parent, name)?;
        match self.fs.stat_inode(ino)?.file_type {
            FT_DIR => self.remove_directory(path),
            FT_FILE | FT_SYMLINK => self.unlink_file(path),
            _ => Err(AuthorizationError::Denied),
        }
    }

    /// Choose the rename transaction by the source inode, not by a
    /// user-supplied type or a separate unlocked stat.
    pub fn rename_entry(&mut self, old: &str, new: &str, mtime: u64) -> Result<()> {
        let (parent, name) = self.parent(old)?;
        let ino = self.fs.lookup(parent, name)?;
        match self.fs.stat_inode(ino)?.file_type {
            FT_DIR => self.rename_directory(old, new, mtime),
            FT_FILE | FT_SYMLINK => self.rename_replace_file(old, new, mtime),
            _ => Err(AuthorizationError::Denied),
        }
    }

    /// Remove only an empty directory, without following a final symlink.
    /// The filesystem checks emptiness inside the same transaction.
    pub fn remove_directory(&mut self, path: &str) -> Result<()> {
        let (parent, name) = self.parent(path)?;
        let ino = self.fs.lookup(parent, name)?;
        self.check_scope(ino)?;
        if self.fs.stat_inode(ino)?.file_type != FT_DIR
            || !permits_remove(self.identity, self.fs.inode_permissions(parent)?,
                self.fs.inode_permissions(ino)?) {
            return Err(AuthorizationError::Denied);
        }
        Ok(self.fs.unlink(parent, name)?)
    }

    /// Atomic replacement for regular files and symlinks. Check sticky
    /// directory restrictions on BOTH names; never follow either final link.
    /// The existing no-clobber rename_file API remains available.
    pub fn rename_replace_file(&mut self, old: &str, new: &str, mtime: u64) -> Result<()> {
        let (from, old_name) = self.parent(old)?;
        let (to, new_name) = self.parent(new)?;
        let source = self.fs.lookup(from, old_name)?;
        self.check_scope(source)?;
        if !matches!(self.fs.stat_inode(source)?.file_type, FT_FILE | FT_SYMLINK)
            || !permits_remove(self.identity, self.fs.inode_permissions(from)?,
                self.fs.inode_permissions(source)?) {
            return Err(AuthorizationError::Denied);
        }
        match self.fs.lookup(to, new_name) {
            Ok(victim) => {
                self.check_scope(victim)?;
                if !matches!(self.fs.stat_inode(victim)?.file_type, FT_FILE | FT_SYMLINK)
                    || !permits_remove(self.identity, self.fs.inode_permissions(to)?,
                        self.fs.inode_permissions(victim)?) {
                    return Err(AuthorizationError::Denied);
                }
            }
            Err(FsError::NotFound) => {},
            Err(e) => return Err(e.into()),
        }
        Ok(self.fs.rename_replace_owned(from, old_name, to, new_name, mtime)?)
    }

    /// Move a directory, optionally replacing an empty directory. Reject
    /// cycles using resolved inode ancestry even through intermediate links.
    pub fn rename_directory(&mut self, old: &str, new: &str, mtime: u64) -> Result<()> {
        let (from, old_name) = self.parent(old)?;
        let (to, new_name, ancestry) = self.parent_with_ancestry(new)?;
        let source = self.fs.lookup(from, old_name)?;
        self.check_scope(source)?;
        if source == ROOT_INODE || self.fs.stat_inode(source)?.file_type != FT_DIR
            || !permits_remove(self.identity, self.fs.inode_permissions(from)?,
                self.fs.inode_permissions(source)?) {
            return Err(AuthorizationError::Denied);
        }
        if ancestry.contains(&source) { return Err(AuthorizationError::InvalidPath); }
        match self.fs.lookup(to, new_name) {
            Ok(victim) => {
                self.check_scope(victim)?;
                if victim == ROOT_INODE || self.fs.stat_inode(victim)?.file_type != FT_DIR
                    || !permits_remove(self.identity, self.fs.inode_permissions(to)?,
                        self.fs.inode_permissions(victim)?) {
                    return Err(AuthorizationError::Denied);
                }
            }
            Err(FsError::NotFound) => {},
            Err(e) => return Err(e.into()),
        }
        Ok(self.fs.rename_directory_owned(from, old_name, to, new_name, &ancestry, self.root, mtime)?)
    }

    pub fn rename_file(&mut self, old: &str, new: &str, mtime: u64) -> Result<()> {
        let (from, old_name) = self.parent(old)?;
        let (to, new_name) = self.parent(new)?;
        let ino = self.fs.lookup(from, old_name)?;
        self.check_scope(ino)?;
        if !matches!(self.fs.stat_inode(ino)?.file_type, FT_FILE | FT_SYMLINK)
            || !permits_remove(self.identity, self.fs.inode_permissions(from)?, self.fs.inode_permissions(ino)?) {
            return Err(AuthorizationError::Denied);
        }
        // No replacement: ordinary rename must not bypass sticky checks at destination.
        match self.fs.lookup(to, new_name) {
            Err(FsError::NotFound) => {},
            Ok(_) => return Err(AuthorizationError::Filesystem(FsError::Exists)),
            Err(e) => return Err(e.into()),
        }
        Ok(self.fs.rename(from, old_name, to, new_name, mtime)?)
    }
    /// Unprivileged ownership update: only the inode owner may select
    /// one of their authenticated groups. No UID transfer or UID-0 bypass.
    /// Drop set-ID bits on a group change; do not introduce new privileges.
    pub fn change_group(&mut self, path: &str, gid: u32) -> Result<()> {
        self.change_owner(path, None, Some(gid))
    }

    /// Restricted chown: an explicit UID must equal the current owner.
    /// No transfer of ownership, even for numeric root. A missing field
    /// leaves it unchanged (Linux chown's -1 sentinel).
    pub fn change_owner(&mut self, path: &str, uid: Option<u32>, gid: Option<u32>) -> Result<()> {
        self.require_writable()?;
        let ino = self.resolve(path)?;
        self.check_scope(ino)?;
        if self.root!=ROOT_INODE && ino==self.root {return Err(AuthorizationError::Denied);}
        let mut perms = self.fs.inode_permissions(ino)?;
        if self.identity.uid != perms.uid || self.identity.uid == u32::MAX
            || uid.is_some_and(|uid| uid != perms.uid) {
            return Err(AuthorizationError::Denied);
        }
        let Some(gid) = gid else { return Ok(()); };
        if gid == u32::MAX || !self.identity.in_group(gid) {
            return Err(AuthorizationError::Denied);
        }
        if perms.gid == gid { return Ok(()); }
        perms.gid = gid;
        perms.mode &= !0o6000;
        Ok(self.fs.set_permissions_offline(ino, perms)?)
    }

    /// Trusted account-administration operation. The kernel caller MUST
    /// authenticate its global UserAdmin capability before invoking this
    /// method. UID zero alone never authorizes it. Keep ancestor search
    /// checks and drop set-ID bits on any ownership transfer.
    pub fn transfer_owner_as_admin(&mut self, path: &str, uid: Option<u32>, gid: Option<u32>) -> Result<()> {
        self.require_writable()?;
        if uid == Some(u32::MAX) || gid == Some(u32::MAX) { return Err(AuthorizationError::InvalidPath); }
        let ino = self.resolve(path)?;
        if ino == ROOT_INODE || self.root!=ROOT_INODE { return Err(AuthorizationError::Denied); }
        let mut perms = self.fs.inode_permissions(ino)?;
        let new_uid = uid.unwrap_or(perms.uid);
        let new_gid = gid.unwrap_or(perms.gid);
        if new_uid == perms.uid && new_gid == perms.gid { return Ok(()); }
        perms.uid = new_uid;
        perms.gid = new_gid;
        perms.mode &= !0o6000;
        Ok(self.fs.set_permissions_offline(ino, perms)?)
    }

    /// Explicit timestamps require ownership and a writable scope.
    pub fn set_mtime(&mut self, path: &str, mtime: u64) -> Result<()> {
        self.require_writable()?;
        let ino = self.resolve(path)?;
        self.check_scope(ino)?;
        if self.root != ROOT_INODE && ino == self.root { return Err(AuthorizationError::Denied); }
        if self.identity.uid != self.fs.inode_permissions(ino)?.uid || self.identity.uid == u32::MAX {
            return Err(AuthorizationError::Denied);
        }
        Ok(self.fs.set_mtime(ino, mtime)?)
    }

    pub fn chmod(&mut self, path: &str, mode: u16) -> Result<()> {
        self.require_writable()?;
        let ino = self.resolve(path)?;
        self.check_scope(ino)?;
        if self.root!=ROOT_INODE && ino==self.root {return Err(AuthorizationError::Denied);}
        let mut perms = self.fs.inode_permissions(ino)?;
        if !permits_chmod(self.identity, perms, mode) { return Err(AuthorizationError::Denied); }
        perms.mode = mode;
        Ok(self.fs.set_permissions_offline(ino, perms)?)
    }
}


/// Explicit rights; no integer bitmask from userspace can manufacture a
/// handle. Executable data requires both read and execute in this initial
/// conservative implementation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileAccess { Read, Write, WritePositioned, ReadWrite, ReadWriteAppend, Execute, Directory }
impl FileAccess {
    fn required(self) -> Access {
        match self {
            Self::Read => Access::READ,
            Self::Write | Self::WritePositioned => Access::WRITE,
            Self::ReadWrite | Self::ReadWriteAppend => Access::READ.union(Access::WRITE),
            Self::Execute => Access::READ.union(Access::EXECUTE),
            Self::Directory => Access::LIST_DIRECTORY,
        }
    }
}

/// Borrow-scoped open file authorization. Not yet a persistent kernel FD:
/// there is deliberately no exposed inode number, clone or delegation.
/// Holding the exclusive borrow prevents unlink/reuse and mount substitution.
pub struct AuthorizedFile<'a, 'id, D: BlockDevice> {
    fs: &'a mut Sosofs<D>,
    ino: u64,
    identity: Identity<'id>,
    mode: FileAccess,
    scope: Option<NamespaceRoot>,
    transaction_limit: Option<u64>,
}
impl<D: BlockDevice> AuthorizedFile<'_, '_, D> {
    fn check(&mut self, access: Access) -> Result<()> {
        if let Some(scope)=self.scope {
            check_scope_inode(self.fs,scope.ino,self.ino)?;
            if scope.read_only && access.0 & Access::WRITE.0 != 0 {return Err(AuthorizationError::Denied);}
        }
        if self.mode.required().0 & access.0 != access.0
            || self.fs.stat_inode(self.ino)?.file_type != (if self.mode == FileAccess::Directory { FT_DIR } else { FT_FILE })
            || !permits(self.identity, self.fs.inode_permissions(self.ino)?, access) {
            return Err(AuthorizationError::Denied);
        }
        Ok(())
    }

    /// Revalidate the complete rights of this descriptor without mutation.
    pub fn validate(&mut self) -> Result<()> { self.check(self.mode.required()) }

    /// Metadata is exposed only through a currently authorized handle.
    /// The inode number is a volume-local stat identity, not a VFS handle.
    pub fn metadata(&mut self) -> Result<(u64, crate::layout::InodeItem, InodePermissions)> {
        self.validate()?;
        Ok((self.ino, self.fs.stat_inode(self.ino)?, self.fs.inode_permissions(self.ino)?))
    }

    /// Check the presence of a visible direct child through the directory
    /// descriptor. Listing does not require READ permission on the child,
    /// and never follows a symlink or returns a raw inode handle.
    pub fn directory_contains(&mut self, name: &str) -> Result<bool> {
        if self.mode != FileAccess::Directory { return Err(FsError::NotADir.into()); }
        self.check(Access::LIST_DIRECTORY)?;
        if name.is_empty() || name.len() > NAME_MAX || name == "." || name == ".."
            || name.contains('/') || name.as_bytes().contains(&0) {
            return Err(AuthorizationError::InvalidPath);
        }
        if name == V12_WHITEOUT_DIR { return Ok(false); }
        match self.fs.lookup(self.ino, name) {
            Ok(_) => Ok(true),
            Err(FsError::NotFound) => Ok(false),
            Err(e) => Err(e.into()),
        }
    }

    /// Bounded directory enumeration. Recheck permissions on every call,
    /// and never turn the returned inode numbers into legacy VFS handles.
    /// The cursor is an ordinal in the current tree order; concurrent
    /// directory mutations may change that order (not a snapshot).
    pub fn directory_page(&mut self, skip: usize, max: usize)
        -> Result<Vec<(String, u64, u8)>> {
        use crate::layout::{Key, KIND_DIRENT, DirentItem, ITEM_PAYLOAD};
        use zerocopy::FromBytes;
        if self.mode != FileAccess::Directory { return Err(FsError::NotADir.into()); }
        self.check(Access::LIST_DIRECTORY)?;
        if max == 0 || max > 64 { return Err(AuthorizationError::InvalidPath); }
        let (min, end) = Key::range(self.ino, KIND_DIRENT);
        let mut rows: Vec<[u8; ITEM_PAYLOAD]> = Vec::new();
        rows.try_reserve_exact(max).map_err(|_| FsError::NoSpace)?;
        let mut remaining = skip;
        let mut invalid=false;
        self.fs.find_first(min, end, &mut |payload| {
            let Ok((entry,_))=DirentItem::read_from_prefix(payload) else {invalid=true;return true;};
            if entry.name_len==0 || usize::from(entry.name_len)>NAME_MAX {invalid=true;return true;}
            if entry.name_bytes()==V12_WHITEOUT_DIR.as_bytes() {return false;}
            if remaining != 0 { remaining -= 1; return false; }
            rows.push(*payload);
            rows.len() == max
        })?;
        if invalid {return Err(FsError::Corrupt.into());}
        let mut result = Vec::new();
        result.try_reserve_exact(rows.len()).map_err(|_| FsError::NoSpace)?;
        for payload in rows {
            let (entry, _) = DirentItem::read_from_prefix(&payload).map_err(|_| FsError::Corrupt)?;
            if entry.name_len == 0 || usize::from(entry.name_len) > crate::layout::NAME_MAX {
                return Err(FsError::Corrupt.into());
            }
            let name = core::str::from_utf8(entry.name_bytes()).map_err(|_| FsError::Corrupt)?;
            if name.is_empty() || name == "." || name == ".." || name.contains('/') || name.as_bytes().contains(&0) { return Err(FsError::Corrupt.into()); }
            let ino = entry.child.get();
            let kind = self.fs.stat_inode(ino)?.file_type;
            self.fs.inode_permissions(ino)?;
            if !matches!(kind, FT_DIR | FT_FILE | FT_SYMLINK) { return Err(FsError::Corrupt.into()); }
            result.push((String::from(name), ino, kind));
        }
        Ok(result)
    }

    /// Linux enumeration prepends synthetic dot entries. The parent is
    /// resolved from the directory's current identity, never from a stale
    /// pathname, and the scoped root is its own parent.
    pub fn directory_page_posix(&mut self, hint: &str, skip: usize, max: usize)
        -> Result<Vec<(String, u64, u8)>> {
        if self.mode != FileAccess::Directory { return Err(FsError::NotADir.into()); }
        self.check(Access::LIST_DIRECTORY)?;
        if max == 0 || max > 64 { return Err(AuthorizationError::InvalidPath); }
        if skip >= 2 { return self.directory_page(skip - 2, max); }
        let mut result = Vec::new();
        result.try_reserve_exact(max).map_err(|_| FsError::NoSpace)?;
        if skip == 0 { result.push((String::from("."), self.ino, FT_DIR)); }
        if result.len() < max {
            let root = self.scope.map_or(ROOT_INODE, |s| s.ino);
            let parent = if self.ino == root { root } else {
                let mut view = match self.scope {
                    Some(scope) => AuthorizedV12::scoped(&mut *self.fs, self.identity, 0o077, scope)?,
                    None => AuthorizedV12::new(&mut *self.fs, self.identity, 0o077),
                };
                let canonical = view.directory_path_for_inode(self.ino, hint)?;
                let (prefix, _) = canonical.rsplit_once('/').ok_or(AuthorizationError::InvalidPath)?;
                view.directory_identity(if prefix.is_empty() { "/" } else { prefix })?.0
            };
            result.push((String::from(".."), parent, FT_DIR));
        }
        let remaining = max - result.len();
        if remaining > 0 { result.extend(self.directory_page(0, remaining)?); }
        Ok(result)
    }

    /// Return at most the requested bytes, limited by EOF.
    pub fn read_at(&mut self, offset: usize, out: &mut [u8]) -> Result<usize> {
        if self.mode == FileAccess::Directory { return Err(FsError::NotAFile.into()); }
        self.check(Access::READ)?;
        let size = self.fs.stat_inode(self.ino)?.size.get();
        let n = size.saturating_sub(offset as u64).min(out.len() as u64) as usize;
        if n != 0 { self.fs.read_file_range(self.ino, offset, n, &mut out[..n])?; }
        Ok(n)
    }

    pub fn append(&mut self, data: &[u8], mtime: u64) -> Result<()> {
        self.check(Access::WRITE)?;
        self.fs.guard_image_write(self.ino)?;
        check_quota_growth(self.fs, self.scope, data.len() as u64)?;
        let ino=self.ino;
        let offset=usize::try_from(self.fs.stat_inode(ino)?.size.get()).map_err(|_|FsError::NoSpace)?;
        with_transaction_limit(self.fs,self.transaction_limit,|fs|{fs.write_v12_at(ino,offset,data,mtime)?;Ok(())})
    }

    /// Bounded positioned write through a read-write handle. Rewrites
    /// only the touched extents, regardless of the total file size.
    /// Holes remain unsupported; authorization and commit are atomic.
    pub fn write_at(&mut self, offset: usize, data: &[u8], mtime: u64) -> Result<usize> {
        if !matches!(self.mode, FileAccess::WritePositioned | FileAccess::ReadWrite) { return Err(AuthorizationError::Denied); }
        self.check(self.mode.required())?;
        self.fs.guard_image_write(self.ino)?;
        let size = usize::try_from(self.fs.stat_inode(self.ino)?.size.get())
            .map_err(|_| AuthorizationError::InvalidPath)?;
        let end = offset.checked_add(data.len()).ok_or(AuthorizationError::InvalidPath)?;
        if offset > size { return Err(AuthorizationError::InvalidPath); }
        check_quota_growth(self.fs, self.scope, end.saturating_sub(size) as u64)?;
        let ino=self.ino;
        with_transaction_limit(self.fs,self.transaction_limit,|fs|Ok(fs.write_v12_at(ino,offset,data,mtime)?))
    }

    pub fn truncate(&mut self, size: u64, mtime: u64) -> Result<()> {
        self.check(Access::WRITE)?;
        self.fs.guard_image_write(self.ino)?;
        let old = self.fs.stat_inode(self.ino)?.size.get();
        if size == old { return Ok(()); }
        let ino=self.ino;
        if size < old { return with_transaction_limit(self.fs,self.transaction_limit,|fs|Ok(fs.truncate_file(ino,size,mtime)?)); }
        // Dense legacy format: extend in bounded chunks in a single
        // transaction, preserving quotas and the configured physical floor.
        let growth=size-old;
        usize::try_from(size).map_err(|_|FsError::NoSpace)?;
        check_quota_growth(self.fs,self.scope,growth)?;
        with_transaction_limit(self.fs,self.transaction_limit,|fs|Ok(fs.extend_v12_zeroes(ino,size,mtime)?))
    }

    /// A bounded copy for an executable page, not an actual VM mapping.
    /// No writable mapping or execute permission can be derived from Read.
    pub fn executable_page(&mut self, offset: usize, out: &mut [u8; 4096]) -> Result<usize> {
        self.check(Access::READ.union(Access::EXECUTE))?;
        out.fill(0);
        self.read_at(offset, out)
    }
}

/// Kernel-issued process identity including an incarnation/session epoch.
/// Do not construct from untrusted syscall arguments. For now only host
/// namespace is admitted, until the namespace-aware VFS is integrated.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DescriptorOwner {
    pub process: u64,
    pub epoch: u64,
    pub namespace: u64,
}

#[derive(Clone, Copy)]
struct DescriptorEntry {
    owner: DescriptorOwner,
    uid: u32,
    gid: u32,
    ino: u64,
    mode: FileAccess,
    scope: Option<NamespaceRoot>,
    /// Host output handed to a container by its administrator. It names no
    /// inode of the container's own roots; see `delegate_output`.
    output: bool,
}

/// Sorted, fallibly reserved slots. Registry IDs are monotonic, so
/// insertion normally appends. Unlike BTreeMap insertion, reservation
/// can fail before any filesystem mutation is published.
struct RegistrySlots<T>{rows:Vec<(u64,T)>}
impl<T> RegistrySlots<T>{
    fn new()->Self{Self{rows:Vec::new()}}
    fn len(&self)->usize{self.rows.len()}
    fn is_empty(&self)->bool{self.rows.is_empty()}
    fn reserve(&mut self)->Result<()>{
        self.rows.try_reserve(1).map_err(|_|FsError::NoSpace.into())
    }
    fn index(&self,id:&u64)->core::result::Result<usize,usize>{
        self.rows.binary_search_by_key(id,|(key,_)|*key)
    }
    fn get(&self,id:&u64)->Option<&T>{self.index(id).ok().map(|i|&self.rows[i].1)}
    fn get_mut(&mut self,id:&u64)->Option<&mut T>{
        let i=self.index(id).ok()?;Some(&mut self.rows[i].1)
    }
    fn contains_key(&self,id:&u64)->bool{self.index(id).is_ok()}
    fn iter(&self)->impl Iterator<Item=(&u64,&T)>{self.rows.iter().map(|(id,value)|(id,value))}
    fn values(&self)->impl Iterator<Item=&T>{self.rows.iter().map(|(_,value)|value)}
    fn insert_reserved(&mut self,id:u64,value:T){
        match self.index(&id){
            Ok(i)=>self.rows[i].1=value,
            Err(i)=>{assert!(self.rows.len()<self.rows.capacity());self.rows.insert(i,(id,value));},
        }
    }
    fn remove(&mut self,id:&u64){if let Ok(i)=self.index(id){self.rows.remove(i);}}
    fn retain(&mut self,mut keep:impl FnMut(&u64,&T)->bool){
        self.rows.retain(|(id,value)|keep(id,value));
    }
}

/// Optional administrator/admission budgets, not on-disk limits.
/// A None budget allows allocation until resource exhaustion.
#[derive(Clone,Copy,Debug,Default,PartialEq,Eq)]
pub struct RegistryLimits{
    pub descriptors:Option<usize>,
    pub namespaces:Option<usize>,
}

/// Mount-local descriptor registry. IDs are never reused during
/// this mount; destroying the registry invalidates all its descriptors.
pub(crate) struct DescriptorTable{
    entries:RegistrySlots<DescriptorEntry>,
    next:u64,
    overlays:RegistrySlots<LiveOverlay>,
    overlay_dirs:RegistrySlots<OverlayDirAnchor>,
    last_overlay_id:u64,
    limits:RegistryLimits,
}
struct LiveOverlay{
    table:OverlayMountTable,
    retired:bool,
    descriptor_limit:Option<usize>,
    descriptor_count:usize,
}
#[derive(Clone)]
struct OverlayDirAnchor{
    mount:String,
    scope:NamespaceRoot,
    ino:u64,
    hint:String,
}
impl DescriptorTable{
    pub(crate) fn new()->Self{
        Self{entries:RegistrySlots::new(),next:1,overlays:RegistrySlots::new(),
            overlay_dirs:RegistrySlots::new(),last_overlay_id:0,limits:RegistryLimits::default()}
    }
    pub(crate) fn set_limits(&mut self,limits:RegistryLimits){self.limits=limits;}
    pub(crate) fn set_overlay_descriptor_limit(&mut self,namespace:u64,limit:Option<usize>)->Result<()>{
        let entry=self.overlays.get_mut(&namespace).ok_or(AuthorizationError::Denied)?;
        if entry.retired{return Err(AuthorizationError::Denied);}
        entry.descriptor_limit=limit;Ok(())
    }
    pub(crate) fn overlay_descriptor_usage(&self,namespace:u64)->Result<usize>{
        Ok(self.overlays.get(&namespace).ok_or(AuthorizationError::Denied)?.descriptor_count)
    }
    fn reserve_descriptor(&mut self,namespace:u64)->Result<()>{
        if self.limits.descriptors.is_some_and(|n|self.entries.len()>=n)
            || self.next.checked_add(1).is_none(){return Err(FsError::NoSpace.into());}
        if let Some(entry)=self.overlays.get(&namespace){
            if entry.retired{return Err(AuthorizationError::Denied);}
            if entry.descriptor_count==usize::MAX || entry.descriptor_limit.is_some_and(|n|entry.descriptor_count>=n){
                return Err(FsError::NoSpace.into());
            }
        }
        self.entries.reserve()
    }
    fn reserve_namespace(&mut self)->Result<()>{
        if self.limits.namespaces.is_some_and(|n|self.overlays.len()>=n){
            return Err(FsError::NoSpace.into());
        }
        self.overlays.reserve()
    }
    /// Admission and guard publication share the exclusive volume lock.
    /// Namespace ids must increase: retired ids can never be resurrected.
    pub(crate) fn admit_overlay<D:BlockDevice>(&mut self,fs:&mut Sosofs<D>, namespace:u64,
        setup:Identity<'_>, topology:OverlayRoots, external:&[RootReservation])->Result<()> {
        self.admit_overlay_mounts(fs,namespace,setup,OverlayMountTable::new(topology),external)
    }
    pub(crate) fn admit_overlay_mounts<D:BlockDevice>(&mut self,fs:&mut Sosofs<D>, namespace:u64,
        setup:Identity<'_>, table:OverlayMountTable, external:&[RootReservation])->Result<()> {
        if namespace==0 || namespace<=self.last_overlay_id
            || self.entries.values().any(|e|e.owner.namespace==namespace && !e.output) {
            return Err(AuthorizationError::Denied);
        }
        self.reserve_namespace()?;
        let mut live=self.overlay_reservations()?;
        live.try_reserve(external.len()).map_err(|_|FsError::NoSpace)?;
        live.extend_from_slice(external);
        if !table.revalidate(fs,setup,&live)? {
            return Err(AuthorizationError::Denied);
        }
        // External single-root reservations are checked for conflicts,
        // but only the overlay registry manages its own guard lifetime.
        let mut guards=self.overlay_reservations()?;
        let candidate=table.reservations()?;
        guards.try_reserve(candidate.len()).map_err(|_|FsError::NoSpace)?;
        guards.extend(candidate);
        let mut limits=self.physical_limits(&[])?;
        if table.has_storage_limits() {
            let budget=catalog_item_budget(fs);
            table.check_usage(table.storage_usage(fs,budget)?)?;
        }
        if table.has_enforced_limits() {
            limits.try_reserve(1).map_err(|_|FsError::NoSpace)?;
            limits.push(table.clone());
            // Admission is also checked against committed usage, before
            // changing guards, namespace ids or the active limit set.
            check_shared_volume_limits(fs,&limits)?;
        }
        install_image_guards(fs,&guards)?;
        fs.physical_limits=limits;
        // Delegated outputs reach the namespace before its admission.
        let descriptor_count=self.entries.values().filter(|e|e.owner.namespace==namespace).count();
        self.overlays.insert_reserved(namespace,LiveOverlay{table,retired:false,descriptor_limit:None,descriptor_count});
        self.last_overlay_id=namespace;
        Ok(())
    }
    fn physical_limits(&self,exclude:&[u64])->Result<Vec<OverlayMountTable>> {
        let mut limits=Vec::new();
        for (&namespace,entry) in self.overlays.iter() {
            if exclude.contains(&namespace) || !entry.table.has_enforced_limits(){continue;}
            limits.try_reserve(1).map_err(|_|FsError::NoSpace)?;
            limits.push(entry.table.clone());
        }
        Ok(limits)
    }
    pub(crate) fn overlay_reservations(&self)->Result<Vec<RootReservation>> {
        let mut live=Vec::new();
        for entry in self.overlays.values() {
            let reservations=entry.table.reservations()?;
            live.try_reserve(reservations.len()).map_err(|_|FsError::NoSpace)?;
            live.extend(reservations);
        }
        Ok(live)
    }
    pub(crate) fn registered_overlay(&self,namespace:u64)->Result<&OverlayRoots> {
        let table=self.registered_mounts(namespace)?;
        // Legacy callers cannot bypass mounted subtrees.
        if table.mounts.len()!=1 {return Err(AuthorizationError::Denied);}
        Ok(&table.mounts[0].1)
    }
    // Only use after checking ownership of an existing descriptor.
    // Retired entries remain pinned by reap_overlays until all leases close.
    fn overlay_lease_mounts(&self,namespace:u64)->Result<&OverlayMountTable> {
        self.overlays.get(&namespace).map(|o|&o.table)
            .ok_or(AuthorizationError::Denied)
    }
    pub(crate) fn registered_mounts(&self,namespace:u64)->Result<&OverlayMountTable> {
        self.overlays.get(&namespace).filter(|o|!o.retired).map(|o|&o.table)
            .ok_or(AuthorizationError::Denied)
    }
    pub(crate) fn overlay_for_upper(&self,scope:Option<NamespaceRoot>)->Result<Option<&OverlayRoots>> {
        let Some(scope)=scope else{return Ok(None);};
        for entry in self.overlays.values() {
            for (_,topology) in &entry.table.mounts {
                if topology.upper()==scope {
                    if entry.retired || entry.table.mounts.len()!=1 {return Err(AuthorizationError::Denied);}
                    return Ok(Some(topology));
                }
            }
        }
        Ok(None)
    }
    pub(crate) fn mount_namespace_for_root(&self,scope:Option<NamespaceRoot>)->Result<Option<u64>> {
        let Some(scope)=scope else{return Ok(None);};
        for (&namespace,entry) in self.overlays.iter() {
            for (index,(_,topology)) in entry.table.mounts.iter().enumerate() {
                if topology.upper()==scope {
                    if entry.retired || index!=0 {return Err(AuthorizationError::Denied);}
                    return Ok(Some(namespace));
                }
            }
        }
        Ok(None)
    }
    pub(crate) fn has_overlays(&self)->bool { !self.overlays.is_empty() }
    pub(crate) fn retire_overlay<D:BlockDevice>(&mut self,fs:&mut Sosofs<D>,namespace:u64)->Result<()> {
        let entry=self.overlays.get_mut(&namespace).ok_or(AuthorizationError::Denied)?;
        entry.retired=true;
        self.reap_overlays(fs)
    }
    /// Keep a retired overlay until all of its descriptors are gone.
    /// A failed rebuild leaves the old guard and reservation in force.
    pub(crate) fn reap_overlays<D:BlockDevice>(&mut self,fs:&mut Sosofs<D>)->Result<()> {
        let mut live=Vec::new();
        let mut dead=Vec::new();
        for (&namespace,entry) in self.overlays.iter() {
            if entry.retired && entry.descriptor_count==0 && !self.entries.values().any(|e|e.owner.namespace==namespace) {
                dead.try_reserve(1).map_err(|_|FsError::NoSpace)?;
                dead.push(namespace);
            } else {
                let reservations=entry.table.reservations()?;
                live.try_reserve(reservations.len()).map_err(|_|FsError::NoSpace)?;
                live.extend(reservations);
            }
        }
        if dead.is_empty(){return Ok(());}
        let limits=self.physical_limits(&dead)?;
        install_image_guards(fs,&live)?;
        fs.physical_limits=limits;
        for namespace in dead {self.overlays.remove(&namespace);}
        Ok(())
    }
    fn check_overlay_topology(&self,namespace:u64,topology:&OverlayRoots)->Result<()> {
        if let Some(entry)=self.overlays.get(&namespace) {
            if entry.retired || entry.table.mounts.len()!=1 || &entry.table.mounts[0].1!=topology {return Err(AuthorizationError::Denied);}
        } else if namespace!=0 && namespace<=self.last_overlay_id {
            return Err(AuthorizationError::Denied);
        }
        Ok(())
    }
    fn require_plain_namespace(&self,namespace:u64)->Result<()> {
        if self.overlays.contains_key(&namespace) {return Err(AuthorizationError::Denied);}
        Ok(())
    }
    fn valid(owner: DescriptorOwner) -> bool {
        owner.process != 0 && owner.epoch != 0
    }
    fn insert(&mut self, entry: DescriptorEntry) -> Result<u64> {
        self.reserve_descriptor(entry.owner.namespace)?;
        let id = self.next;
        self.next = id.checked_add(1).ok_or(FsError::NoSpace)?;
        self.entries.insert_reserved(id,entry);
        if let Some(overlay)=self.overlays.get_mut(&entry.owner.namespace){overlay.descriptor_count+=1;}
        Ok(id)
    }
    pub(crate) fn open<D: BlockDevice>(&mut self, fs: &mut Sosofs<D>, owner: DescriptorOwner,
        identity: Identity<'_>, path: &str, mode: FileAccess) -> Result<u64> {
        self.open_scoped(fs,owner,identity,path,mode,None)
    }
    pub(crate) fn open_scoped<D:BlockDevice>(&mut self,fs:&mut Sosofs<D>,
        owner:DescriptorOwner,identity:Identity<'_>,path:&str,mode:FileAccess,
        scope:Option<NamespaceRoot>) -> Result<u64> {
        if !Self::valid(owner) || scope.is_some()!=(owner.namespace!=0) {return Err(AuthorizationError::Denied);}
        self.require_plain_namespace(owner.namespace)?;
        let mut view=match scope {
            Some(root)=>AuthorizedV12::scoped(fs,identity,0o777,root)?,
            None=>AuthorizedV12::new(fs,identity,0o777),
        };
        if matches!(mode,FileAccess::Write|FileAccess::WritePositioned|FileAccess::ReadWrite|FileAccess::ReadWriteAppend) {view.require_writable()?;}
        let ino = view.resolve(path)?;
        let expected = if mode == FileAccess::Directory { FT_DIR } else { FT_FILE };
        if view.fs.stat_inode(ino)?.file_type != expected { return Err(AuthorizationError::Denied); }
        view.check(ino, mode.required())?;
        self.insert(DescriptorEntry { owner, uid: identity.uid, gid: identity.gid, ino, mode, scope, output: false })
    }
    /// Open a regular file in the merged view as an inode-bound read
    /// lease. No lower write mode, no directory lease, no legacy fallback.
    /// The kernel must bind the trusted topology to owner.namespace and
    /// pin the roots until all leases have gone away.
    pub(crate) fn open_overlay_read<D:BlockDevice>(&mut self,fs:&mut Sosofs<D>,
        owner:DescriptorOwner,identity:Identity<'_>,topology:&OverlayRoots,path:&str,
        follow_final:bool)->Result<u64> {
        if !Self::valid(owner) || owner.namespace==0 {return Err(AuthorizationError::Denied);}
        self.check_overlay_topology(owner.namespace,topology)?;
        let (scope,ino)=overlay_file_target(fs,identity,topology,path,follow_final,Access::READ)?;
        self.insert(DescriptorEntry{owner,uid:identity.uid,gid:identity.gid,ino,
            mode:FileAccess::Read,scope:Some(scope), output: false})
    }

    /// Resolve within the entire namespace before selecting a physical
    /// layer. A caller cannot supply an arbitrary mount-local topology.
    pub(crate) fn open_mounted_read<D:BlockDevice>(&mut self,fs:&mut Sosofs<D>,
        owner:DescriptorOwner,id:Identity<'_>,path:&str,follow_final:bool)->Result<u64> {
        if !Self::valid(owner){return Err(AuthorizationError::Denied);}
        let table=self.registered_mounts(owner.namespace)?;
        let canonical=mount_canonical(fs,id,table,path,follow_final,false)?;
        let (topology,local)=table.route(&canonical)?;
        let (scope,ino)=overlay_file_target(fs,id,topology,local,false,Access::READ)?;
        self.insert(DescriptorEntry{owner,uid:id.uid,gid:id.gid,ino,
            mode:FileAccess::Read,scope:Some(scope), output: false})
    }

    pub(crate) fn open_mounted_mutating<D:BlockDevice>(&mut self,fs:&mut Sosofs<D>,
        owner:DescriptorOwner,id:Identity<'_>,path:&str,mode:FileAccess,
        create:bool,exclusive:bool,truncate:bool,nofollow:bool,
        requested:u16,umask:u16,mtime:u64)->Result<u64> {
        if !Self::valid(owner){return Err(AuthorizationError::Denied);}
        let table=self.registered_mounts(owner.namespace)?;
        let canonical=mount_canonical(fs,id,table,path,!nofollow&&!exclusive,create)?;
        let (topology,local)=table.route(&canonical)?;
        if topology.upper().read_only {return Err(AuthorizationError::Denied);}
        if local=="/" {return Err(FsError::NotAFile.into());}
        let topology=topology.clone();
        let limit=table.transaction_limit();
        with_transaction_limit(fs,limit,|fs|self.open_overlay_mutating_local(fs,owner,id,&topology,local,mode,
            create,exclusive,truncate,true,requested,umask,mtime))
    }

    /// Open a directory using a registered overlay, retaining its
    /// winning physical identity and virtual hint. Subsequent lookup
    /// must revalidate that the anchor still contributes to the merged
    /// directory; never reopen a replacement at a stale name.
    pub(crate) fn open_overlay_directory<D:BlockDevice>(&mut self,fs:&mut Sosofs<D>,
        owner:DescriptorOwner,id:Identity<'_>,path:&str,nofollow:bool)->Result<u64> {
        if !Self::valid(owner) {return Err(AuthorizationError::Denied);}
        let table=self.registered_mounts(owner.namespace)?;
        let virtual_path=mount_canonical(fs,id,table,path,!nofollow,false)?;
        let (topology,local)=table.route(&virtual_path)?;
        let mount=if local=="/" {virtual_path.clone()}
            else if local==virtual_path {String::from("/")}
            else {String::from(&virtual_path[..virtual_path.len()-local.len()])};
        let canonical=String::from(local);
        let rows=overlay_resolve(fs,id,topology.upper(),topology.lowers(),&canonical)?;
        let (scope,ino,kind)=rows[0];
        if kind==FT_SYMLINK {return Err(FsError::SymlinkLoop.into());}
        if kind!=FT_DIR {return Err(FsError::NotADir.into());}
        // Verify all merged contributors, not just the first layer.
        overlay_names(fs,id,topology.upper(),topology.lowers(),&canonical)?;
        self.overlay_dirs.reserve()?;
        let fd=self.insert(DescriptorEntry{owner,uid:id.uid,gid:id.gid,ino,
            mode:FileAccess::Directory,scope:Some(scope), output: false})?;
        self.overlay_dirs.insert_reserved(fd,OverlayDirAnchor{mount,scope,ino,hint:canonical});
        Ok(fd)
    }
    fn overlay_directory_path<D:BlockDevice>(&self,fs:&mut Sosofs<D>,
        owner:DescriptorOwner,fd:u64,id:Identity<'_>)->Result<String> {
        let entry=self.entry(owner,fd,id)?;
        let anchor=self.overlay_dirs.get(&fd).ok_or(AuthorizationError::Denied)?;
        let table=self.overlay_lease_mounts(owner.namespace)?;
        let (topology,_)=table.route(&anchor.mount)?;
        if entry.ino!=anchor.ino || entry.scope!=Some(anchor.scope) || entry.mode!=FileAccess::Directory {
            return Err(AuthorizationError::Denied);
        }
        let canonical={
            let mut view=AuthorizedV12::scoped(fs,id,0o077,anchor.scope)?;
            view.directory_path_for_inode(anchor.ino,&anchor.hint)?
        };
        let rows=overlay_resolve(fs,id,topology.upper(),topology.lowers(),&canonical)?;
        if !rows.contains(&(anchor.scope,anchor.ino,FT_DIR)) {
            return Err(AuthorizationError::Denied);
        }
        // An upper copy of a lower directory may change the winning
        // inode, but not remove the original contributing anchor.
        for (_,ino,kind) in rows {
            if kind!=FT_DIR || !permits(id,fs.inode_permissions(ino)?,Access::LIST_DIRECTORY) {
                return Err(AuthorizationError::Denied);
            }
        }
        let virtual_path=if anchor.mount=="/" {canonical}
            else if canonical=="/" {anchor.mount.clone()}
            else {alloc::format!("{}{}",anchor.mount,canonical)};
        let checked=mount_canonical(fs,id,table,&virtual_path,true,false)?;
        let (selected,_)=table.route(&checked)?;
        if checked!=virtual_path || selected!=topology {return Err(AuthorizationError::Denied);}
        Ok(virtual_path)
    }
    pub(crate) fn overlay_dir_relative<D:BlockDevice>(&self,fs:&mut Sosofs<D>,
        owner:DescriptorOwner,fd:u64,id:Identity<'_>,tail:&str)->Result<String> {
        if tail.is_empty() || tail.starts_with('/') || tail.len()>4096 {
            return Err(AuthorizationError::InvalidPath);
        }
        let base=self.overlay_directory_path(fs,owner,fd,id)?;
        let path=alloc::format!("{}/{}",base.trim_end_matches('/'),tail);
        if path.len()>4096 {return Err(AuthorizationError::InvalidPath);}
        // Do not normalize dot or symlink components here. The next
        // merged lookup must authorize every step.
        Ok(path)
    }
    pub(crate) fn overlay_dir_page<D:BlockDevice>(&self,fs:&mut Sosofs<D>,
        owner:DescriptorOwner,fd:u64,id:Identity<'_>,skip:usize,max:usize,posix:bool)
        ->Result<Vec<(String,u64,u8)>> {
        if max==0 || max>64 {return Err(AuthorizationError::InvalidPath);}
        let canonical=self.overlay_directory_path(fs,owner,fd,id)?;
        let table=self.overlay_lease_mounts(owner.namespace)?;
        let (topology,local)=table.route(&canonical)?;
        let upper=topology.upper();let lowers=topology.lowers();
        let names=overlay_names(fs,id,upper,lowers,local)?;
        let mut out=Vec::new();
        out.try_reserve_exact(max).map_err(|_|FsError::NoSpace)?;
        if posix {
            if skip==0 {out.push((String::from("."),self.overlay_dirs.get(&fd).ok_or(AuthorizationError::Denied)?.ino,FT_DIR));}
            if skip<2 && out.len()<max {
                let parent=canonical.rsplit_once('/').map(|(p,_)|p).unwrap_or("");
                let parent=if parent.is_empty(){"/"}else{parent};
                let checked=mount_canonical(fs,id,table,parent,true,false)?;
                let (parent_topology,relative)=table.route(&checked)?;
                let rows=overlay_resolve(fs,id,parent_topology.upper(),parent_topology.lowers(),relative)?;
                out.push((String::from(".."),rows[0].1,FT_DIR));
            }
        }
        let offset=if posix{skip.saturating_sub(2)}else{skip};
        for (name,kind) in names.into_iter().skip(offset).take(max-out.len()) {
            let path=alloc::format!("{}/{}",canonical.trim_end_matches('/'),name);
            let (selected,relative)=table.route(&path)?;
            // A covered directory entry reports the mounted root inode.
            // Listing does not follow a final symlink.
            let rows=overlay_resolve(fs,id,selected.upper(),selected.lowers(),relative)?;
            if rows[0].2!=kind {return Err(FsError::Corrupt.into());}
            out.push((name,rows[0].1,kind));
        }
        Ok(out)
    }
    pub(crate) fn overlay_dir_metadata<D:BlockDevice>(&self,fs:&mut Sosofs<D>,
        owner:DescriptorOwner,fd:u64,id:Identity<'_>)->Result<(u64,crate::layout::InodeItem,InodePermissions)> {
        self.overlay_directory_path(fs,owner,fd,id)?;
        let ino=self.overlay_dirs.get(&fd).ok_or(AuthorizationError::Denied)?.ino;
        Ok((ino,fs.stat_inode(ino)?,fs.inode_permissions(ino)?))
    }

    /// Resolve in the merged view, authorize before copying, and issue
    /// a writer bound only to the upper inode. A failed open never
    /// leaves an upper copy or a partially materialized parent chain.
    pub(crate) fn open_overlay_mutating<D:BlockDevice>(&mut self,fs:&mut Sosofs<D>,
        owner:DescriptorOwner,id:Identity<'_>,topology:&OverlayRoots,path:&str,
        mode:FileAccess,create:bool,exclusive:bool,truncate:bool,nofollow:bool,
        requested:u16,umask:u16,mtime:u64)->Result<u64> {
        self.check_overlay_topology(owner.namespace,topology)?;
        let limit=self.registered_mounts(owner.namespace)?.transaction_limit();
        with_transaction_limit(fs,limit,|fs|self.open_overlay_mutating_local(fs,owner,id,topology,path,mode,
            create,exclusive,truncate,nofollow,requested,umask,mtime))
    }
    fn open_overlay_mutating_local<D:BlockDevice>(&mut self,fs:&mut Sosofs<D>,
        owner:DescriptorOwner,id:Identity<'_>,topology:&OverlayRoots,path:&str,
        mode:FileAccess,create:bool,exclusive:bool,truncate:bool,nofollow:bool,
        requested:u16,umask:u16,mtime:u64)->Result<u64> {
    if topology.upper().read_only {return Err(AuthorizationError::Denied);}
        if !Self::valid(owner) || owner.namespace==0 || exclusive&&!create
            || !matches!(mode,FileAccess::Write|FileAccess::WritePositioned|FileAccess::ReadWrite|FileAccess::ReadWriteAppend) {
            return Err(AuthorizationError::Denied);
        }
        self.reserve_descriptor(owner.namespace)?;
        let upper=topology.upper();
        let lowers=topology.lowers();
        let path=overlay_canonical(fs,id,upper,lowers,path,!nofollow&&!exclusive,create)?;
        let existing=match overlay_resolve(fs,id,upper,lowers,&path) {
            Ok(rows)=>Some(rows[0]),
            Err(AuthorizationError::Filesystem(FsError::NotFound)) if create=>None,
            Err(e)=>return Err(e),
        };
        if exclusive && existing.is_some(){return Err(FsError::Exists.into());}
        let (source,perms,extra)=if let Some((scope,ino,kind))=existing {
            if kind==FT_SYMLINK {return Err(FsError::SymlinkLoop.into());}
            if kind!=FT_FILE {return Err(FsError::NotAFile.into());}
            let mut perms=fs.inode_permissions(ino)?;
            if !permits(id,perms,mode.required()) {return Err(AuthorizationError::Denied);}
            if scope==upper {
                fs.guard_image_write(ino)?;
                if truncate {fs.truncate_file(ino,0,mtime)?;}
                return self.insert(DescriptorEntry{owner,uid:id.uid,gid:id.gid,ino,mode,scope:Some(upper), output: false});
            }
            // Copying contents requires read authority; truncation
            // discards contents and needs only the requested open rights.
            if !truncate && !permits(id,perms,Access::READ){return Err(AuthorizationError::Denied);}
            perms.mode &= 0o777;
            (Some(ino),Some(perms),if truncate{0}else{fs.stat_inode(ino)?.size.get()})
        }else{(None,None,0)};
        let (prefix,name)=path.rsplit_once('/').ok_or(AuthorizationError::InvalidPath)?;
        AuthorizedV12::<D>::component(name)?;
        let prefix=if prefix.is_empty(){"/"}else{prefix};
        let (anchor,parents,parent_extra,parent_perms)=plan_upper_path(fs,id,upper,lowers,prefix)?;
        if parent_extra!=0 || !permits(id,parent_perms,Access::CHANGE_DIRECTORY)
            || parent_perms.mode & 0o2000 !=0 {return Err(AuthorizationError::Denied);}
        let perms=match perms {
            Some(perms)=>perms,
            None=>creation_permissions(id,parent_perms,requested,umask,false).ok_or(AuthorizationError::Denied)?,
        };
        if !permits(id,perms,mode.required()) {return Err(AuthorizationError::Denied);}
        check_quota_geometry(fs,Some(upper),extra,parents.len()+1)?;
        let aliases=if let Some(source)=source {
            let (aliases,cost)=plan_overlay_aliases(fs,id,upper,lowers,&path,source,parents.len()+1)?;
            check_quota_geometry(fs,Some(upper),extra,cost)?;
            aliases
        }else{Vec::new()};
        let ino=fs.overlay_open_owned(anchor,&parents,name,source,truncate,perms,mtime,&aliases)?;
        self.insert(DescriptorEntry{owner,uid:id.uid,gid:id.gid,ino,mode,scope:Some(upper), output: false})
    }

    /// Create a new regular file and an append-only write descriptor under
    /// the same exclusive borrow. Reserve registry admission before disk
    /// mutation; an existing name (including a dangling symlink) is never
    /// followed or replaced. The authenticated identity owns the new inode.
    pub(crate) fn create_exclusive<D: BlockDevice>(&mut self, fs: &mut Sosofs<D>,
        owner: DescriptorOwner, identity: Identity<'_>, path: &str,
        requested: u16, umask: u16, mtime: u64) -> Result<u64> {
        self.create_exclusive_scoped(fs,owner,identity,path,requested,umask,mtime,None)
    }
    pub(crate) fn create_exclusive_scoped<D:BlockDevice>(&mut self,fs:&mut Sosofs<D>,
        owner:DescriptorOwner,identity:Identity<'_>,path:&str,requested:u16,umask:u16,mtime:u64,
        scope:Option<NamespaceRoot>)->Result<u64> {
        if !Self::valid(owner) || scope.is_some()!=(owner.namespace!=0) {return Err(AuthorizationError::Denied);}
        self.require_plain_namespace(owner.namespace)?;
        self.reserve_descriptor(owner.namespace)?;
        let mut view=match scope {
            Some(root)=>AuthorizedV12::scoped(fs,identity,umask,root)?,
            None=>AuthorizedV12::new(fs,identity,umask),
        };
        let (parent, name) = view.parent(path)?;
        let perms = creation_permissions(identity, view.fs.inode_permissions(parent)?,
            requested, umask, false).ok_or(AuthorizationError::Denied)?;
        // The current prototype rechecks rights on every descriptor operation.
        // Do not publish a file whose resulting permissions deny this writer.
        if !permits(identity, perms, Access::WRITE) {
            return Err(AuthorizationError::Denied);
        }
        if scope.is_some_and(|s| s.quota_bytes != 0) {
            match view.fs.lookup(parent, name) {
                Ok(_) => return Err(FsError::Exists.into()),
                Err(FsError::NotFound) => {},
                Err(e) => return Err(e.into()),
            }
        }
        check_quota_new_entry(view.fs, scope, 0)?;
        let ino = view.fs.create_owned(parent, name, &[], mtime, perms, false)?;
        self.insert(DescriptorEntry { owner, uid: identity.uid, gid: identity.gid,
            ino, mode: FileAccess::Write, scope, output: false })
    }
    /// Open with explicit create/exclusive/truncate semantics. Admission,
    /// path resolution, authorization and any mutation share the volume borrow.
    /// A dangling final symlink is never replaced by a newly created inode.
    pub(crate) fn open_mutating_scoped<D: BlockDevice>(&mut self, fs: &mut Sosofs<D>,
        owner: DescriptorOwner, identity: Identity<'_>, path: &str, mode: FileAccess,
        create: bool, exclusive: bool, truncate: bool, requested: u16, umask: u16,
        mtime: u64, scope: Option<NamespaceRoot>) -> Result<u64> {
        if !Self::valid(owner) || scope.is_some() != (owner.namespace != 0)
            || !matches!(mode, FileAccess::Write | FileAccess::WritePositioned | FileAccess::ReadWrite | FileAccess::ReadWriteAppend)
            || (exclusive && !create) {
            return Err(AuthorizationError::Denied);
        }
        self.require_plain_namespace(owner.namespace)?;
        self.reserve_descriptor(owner.namespace)?;
        let mut view = match scope {
            Some(root) => AuthorizedV12::scoped(fs, identity, umask, root)?,
            None => AuthorizedV12::new(fs, identity, umask),
        };
        view.require_writable()?;
        let existing = if exclusive {
            None
        } else {
            match view.resolve(path) {
                Ok(ino) => Some(ino),
                Err(AuthorizationError::Filesystem(FsError::NotFound)) if create => None,
                Err(e) => return Err(e),
            }
        };
        let ino = if let Some(ino) = existing {
            if view.fs.stat_inode(ino)?.file_type != FT_FILE { return Err(FsError::NotAFile.into()); }
            view.check(ino, mode.required())?;
            if truncate {
                let mut file = AuthorizedFile { fs: &mut *view.fs, ino, identity, mode, scope, transaction_limit:None };
                file.truncate(0, mtime)?;
            }
            ino
        } else {
            if !create { return Err(FsError::NotFound.into()); }
            let (parent, name) = view.parent(path)?;
            match view.fs.lookup(parent, name) {
                Ok(_) => return Err(FsError::Exists.into()),
                Err(FsError::NotFound) => {},
                Err(e) => return Err(e.into()),
            }
            let perms = creation_permissions(identity, view.fs.inode_permissions(parent)?,
                requested, umask, false).ok_or(AuthorizationError::Denied)?;
            if !permits(identity, perms, mode.required()) { return Err(AuthorizationError::Denied); }
            check_quota_new_entry(view.fs, scope, 0)?;
            view.fs.create_owned(parent, name, &[], mtime, perms, false)?
        };
        self.insert(DescriptorEntry { owner, uid: identity.uid, gid: identity.gid, ino, mode, scope, output: false })
    }

    fn entry(&self, owner: DescriptorOwner, id: u64, identity: Identity<'_>) -> Result<DescriptorEntry> {
        let entry = self.entries.get(&id).copied().ok_or(AuthorizationError::Denied)?;
        if !Self::valid(owner) || entry.owner != owner || entry.uid != identity.uid
            || entry.gid != identity.gid { return Err(AuthorizationError::Denied); }
        Ok(entry)
    }
    pub(crate) fn file<'a, 'id, D: BlockDevice>(&self, fs: &'a mut Sosofs<D>, owner: DescriptorOwner,
        id: u64, identity: Identity<'id>) -> Result<AuthorizedFile<'a, 'id, D>> {
        let entry = self.entry(owner, id, identity)?;
        if self.overlay_dirs.contains_key(&id) {return Err(AuthorizationError::Denied);}
        // An unlinked inode fails closed: this prototype does not retain
        // deleted inode contents. Never substitute a newly created path.
        // Retired namespaces retain their budget until the last lease closes.
        let transaction_limit=self.overlays.get(&owner.namespace).and_then(|o|o.table.transaction_limit());
        Ok(AuthorizedFile { fs, ino: entry.ino, identity, mode: entry.mode, scope:entry.scope, transaction_limit })
    }
    pub(crate) fn duplicate<D: BlockDevice>(&mut self, fs: &mut Sosofs<D>, owner: DescriptorOwner,
        id: u64, identity: Identity<'_>, mode: FileAccess) -> Result<u64> {
        let entry = self.entry(owner, id, identity)?;
        if self.overlays.get(&owner.namespace).is_some_and(|o|o.retired) {return Err(AuthorizationError::Denied);}
        if let Some(scope)=entry.scope {check_scope_inode(fs,scope.ino,entry.ino)?;}
        let required = mode.required();
        if (entry.mode == FileAccess::Directory) != (mode == FileAccess::Directory)
            || entry.mode.required().0 & required.0 != required.0
            // Attenuating permissions must not turn an append-only lease
            // into a positioned writer merely because both require WRITE.
            || (matches!(mode, FileAccess::WritePositioned | FileAccess::ReadWrite) && !matches!(entry.mode, FileAccess::WritePositioned | FileAccess::ReadWrite))
            || fs.stat_inode(entry.ino)?.file_type != (if mode == FileAccess::Directory { FT_DIR } else { FT_FILE })
            || !permits(identity, fs.inode_permissions(entry.ino)?, required) {
            return Err(AuthorizationError::Denied);
        }
        let anchor=self.overlay_dirs.get(&id).cloned();
        if anchor.is_some(){
            self.overlay_directory_path(fs,owner,id,identity)?;
            self.overlay_dirs.reserve()?;
        }
        let new=self.insert(DescriptorEntry { mode, ..entry })?;
        if let Some(anchor)=anchor {self.overlay_dirs.insert_reserved(new,anchor);}
        Ok(new)
    }
    /// Trusted fork/exec incarnation delegation, never an arbitrary userspace target.
    /// No namespace crossing, identity changes or rights expansion.
    pub(crate) fn delegate<D: BlockDevice>(&mut self, fs: &mut Sosofs<D>,
        owner: DescriptorOwner, id: u64, identity: Identity<'_>,
        target: DescriptorOwner, target_identity: Identity<'_>) -> Result<u64> {
        let entry = self.entry(owner, id, identity)?;
        if self.overlays.get(&owner.namespace).is_some_and(|o|o.retired) {return Err(AuthorizationError::Denied);}
        if let Some(scope)=entry.scope {check_scope_inode(fs,scope.ino,entry.ino)?;}
        if !Self::valid(target) || target.namespace != owner.namespace
            || target.epoch == owner.epoch
            || target_identity.uid != identity.uid || target_identity.gid != identity.gid
            || !permits(identity, fs.inode_permissions(entry.ino)?, entry.mode.required())
            || !permits(target_identity, fs.inode_permissions(entry.ino)?, entry.mode.required())
            || fs.stat_inode(entry.ino)?.file_type !=
                (if entry.mode == FileAccess::Directory { FT_DIR } else { FT_FILE }) {
            return Err(AuthorizationError::Denied);
        }
        let anchor=self.overlay_dirs.get(&id).cloned();
        if anchor.is_some(){
            self.overlay_directory_path(fs,owner,id,identity)?;
            self.overlay_dirs.reserve()?;
        }
        let new=self.insert(DescriptorEntry { owner: target, ..entry })?;
        if let Some(anchor)=anchor {self.overlay_dirs.insert_reserved(new,anchor);}
        Ok(new)
    }
    /// Hand a host log to a new container, as its stdout or stderr. This is
    /// the only namespace crossing: from the host, write-only, one regular
    /// file, same identity. The trusted caller checks ContainerAdmin. Rights
    /// never grow later: `duplicate` cannot add READ to a write-only entry.
    /// Image guards still apply, so it cannot write into a mounted image.
    pub(crate) fn delegate_output<D: BlockDevice>(&mut self, fs: &mut Sosofs<D>,
        owner: DescriptorOwner, id: u64, identity: Identity<'_>,
        target: DescriptorOwner, target_identity: Identity<'_>) -> Result<u64> {
        let entry = self.entry(owner, id, identity)?;
        if owner.namespace != 0 || target.namespace == 0 || !Self::valid(target)
            || target.epoch == owner.epoch || entry.scope.is_some()
            || !matches!(entry.mode, FileAccess::Write | FileAccess::WritePositioned)
            || target_identity.uid != identity.uid || target_identity.gid != identity.gid
            || fs.stat_inode(entry.ino)?.file_type != FT_FILE
            || !permits(target_identity, fs.inode_permissions(entry.ino)?, entry.mode.required()) {
            return Err(AuthorizationError::Denied);
        }
        fs.guard_image_write(entry.ino)?;
        self.insert(DescriptorEntry { owner: target, output: true, ..entry })
    }
    pub(crate) fn close(&mut self, owner: DescriptorOwner, id: u64, identity: Identity<'_>) -> Result<()> {
        self.entry(owner, id, identity)?;
        self.entries.remove(&id);
        if let Some(overlay)=self.overlays.get_mut(&owner.namespace){
            overlay.descriptor_count=overlay.descriptor_count.checked_sub(1).expect("descriptor accounting");
        }
        self.overlay_dirs.remove(&id);
        Ok(())
    }
    /// Trusted lifecycle hook for process exit or identity replacement.
    pub(crate) fn revoke(&mut self, owner: DescriptorOwner) {
        let before=self.entries.len();
        self.entries.retain(|_, entry| entry.owner != owner);
        let removed=before-self.entries.len();
        if let Some(overlay)=self.overlays.get_mut(&owner.namespace){
            overlay.descriptor_count=overlay.descriptor_count.checked_sub(removed).expect("descriptor accounting");
        }
        self.overlay_dirs.retain(|id,_|self.entries.contains_key(id));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn p(uid: u32, gid: u32, mode: u16) -> InodePermissions { InodePermissions { uid, gid, mode } }
    fn id(uid: u32, gid: u32, groups: &[u32]) -> Identity<'_> { Identity { uid, gid, groups } }

    #[test]
    fn exclusive_owner_group_other_and_no_root_bypass() {
        let inode = p(1000, 100, 0o640);
        assert!(permits(id(1000, 10, &[]), inode, Access::READ.union(Access::WRITE)));
        assert!(permits(id(2000, 10, &[100]), inode, Access::READ));
        assert!(!permits(id(2000, 100, &[]), inode, Access::WRITE));
        assert!(!permits(id(0, 0, &[]), inode, Access::READ));
        assert!(!permits(id(1000, 100, &[]), p(1000, 100, 0o040), Access::READ));
        assert!(!permits(id(2000, 100, &[]), p(1000, 100, 0o004), Access::READ));
    }

    #[test]
    fn directory_search_sticky_and_chmod() {
        let user = id(1000, 100, &[]);
        let other = p(2000, 200, 0o600);
        assert!(!permits(user, p(0, 0, 0o744), Access::SEARCH));
        assert!(!permits_remove(user, p(0, 0, 0o1777), other));
        assert!(permits_remove(user, p(0, 0, 0o1777), p(1000, 100, 0o600)));
        assert!(permits_remove(user, p(0, 0, 0o777), other));
        assert!(!permits_remove(user, p(0, 0, 0o755), other));
        assert!(permits_chmod(user, p(1000, 100, 0o600), 0o644));
        assert!(!permits_chmod(user, other, 0o777));
        assert!(!permits_chmod(user, p(1000, 100, 0o600), 0o4755));
    }

    #[test]
    fn new_inode_uses_authenticated_identity_and_umask() {
        let user = id(1000, 100, &[20]);
        assert_eq!(creation_permissions(user, p(0, 20, 0o770), 0o777, 0o027, false),
            Some(p(1000, 100, 0o640)));
        assert_eq!(creation_permissions(user, p(0, 20, 0o770), 0o777, 0o027, true),
            Some(p(1000, 100, 0o750)));
        assert!(creation_permissions(user, p(0, 0, 0o755), 0o666, 0, false).is_none());
        assert!(creation_permissions(user, p(0, 20, 0o2770), 0o666, 0, false).is_none());
        assert!(creation_permissions(user, p(0, 20, 0o770), 0o4777, 0, false).is_none());
    }
}

#[cfg(test)]
mod metadata_charge_tests {
    use super::*;
    #[test]
    fn packed_metadata_charge_rounds_up_and_checks_overflow() {
        let cap=crate::layout::LEAF_CAP as u64;
        let mut usage=RootStorageUsage::default();
        assert_eq!(usage.metadata_leaf_equivalents(),Some(0));
        usage.inode_items=1;
        assert_eq!(usage.metadata_leaf_equivalents(),Some(1));
        usage.dirent_items=cap-1;
        assert_eq!(usage.metadata_leaf_equivalents(),Some(1));
        usage.extent_items=1;
        assert_eq!(usage.metadata_leaf_equivalents(),Some(2));
        usage.inode_items=u64::MAX;
        assert_eq!(usage.metadata_leaf_equivalents(),None);
    }
}
