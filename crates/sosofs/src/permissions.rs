//! Discretionary access policy shared by offline tests and future VFS callers.
//! A numeric UID (including zero) never grants an implicit bypass.
use crate::layout::InodePermissions;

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
