# SOSOFS symbolic links

The new inode type FT_SYMLINK (3) uses existing checksummed extents to store UTF-8 target bytes. No change to the inode layout or superblock magic. Existing images without links remain readable; older software is not expected to understand the new inode type.

The transactional symlink(dir,name,target,mtime) API rejects duplicate names, empty targets and targets over 4096 bytes. readlink returns the stored target. Unlink and rename operate on the link inode itself. mkfs preserves host links without reading their targets, including dangling links; unsupported special files are rejected.

resolve_scoped(root,path,follow_final) resolves absolute targets relative to the supplied root, relative targets relative to the link parent, and clamps parent traversal at that root. The traversal limit is 40. Legacy resolve deliberately does not follow links: enabling global dereferencing before the VFS carries explicit container roots could break isolation. This PR therefore supplies the filesystem foundation, not transparent path resolution for Linux programs. VFS/syscalls, layered mounts and Socker image transfer are subsequent work. Hard links are out of scope.

Tests: cargo test -p sosofs --features std --test symlink (host). CI validation required before integration.
