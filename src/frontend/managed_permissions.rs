//! Authorization for the managed FUSE frontends.
//!
//! An inode without an NFSv4 ACL is authorized by POSIX DAC (owner/group/other
//! mode bits, root override, sticky-bit delete semantics). An inode with one is
//! authorized *only* by that ordered ACL, so an ALLOW entry can grant a right
//! the mode bits deny and a DENY entry can withhold one the mode bits allow.
//! Kernel `default_permissions` must not be enabled alongside this, or the
//! kernel would apply POSIX DAC first and silently defeat every ACL grant.
use crate::frontend::fuse::Request;
use crate::{
    acl::nfs4::*,
    error::{ArgosError, Result},
    storage::raw::paged_metadata::objects::{NamespaceInode, NamespaceKind},
};

#[derive(Clone, Debug)]
pub(crate) struct Identity {
    pub uid: u32,
    pub gid: u32,
    /// `None` after resolution means the supplementary groups could not be
    /// authenticated, so a request whose decision depends on them must fail
    /// closed. The slot stays empty until a check actually consults groups,
    /// so an owner or root DAC decision does not read `/proc`.
    groups: std::sync::OnceLock<Option<Vec<u32>>>,
    /// Process to read when `groups` is still empty. Zero means the slot was
    /// preset and must not touch `/proc`.
    pid: u32,
}

impl Identity {
    pub(crate) fn fixed(uid: u32, gid: u32, groups: Option<Vec<u32>>) -> Self {
        let slot = std::sync::OnceLock::new();
        let _ = slot.set(groups);
        Self {
            uid,
            gid,
            groups: slot,
            pid: 0,
        }
    }

    pub fn request(req: &Request) -> Self {
        Self {
            uid: req.uid(),
            gid: req.gid(),
            groups: std::sync::OnceLock::new(),
            pid: req.pid(),
        }
    }

    pub(crate) fn groups(&self) -> Option<&Vec<u32>> {
        self.groups
            .get_or_init(|| {
                if self.pid == 0 {
                    return None;
                }
                use super::credentials::{parse_status_groups_for_identity, read_proc_status};
                let mut groups = read_proc_status(self.pid).and_then(|status| {
                    parse_status_groups_for_identity(&status, self.uid, self.gid)
                });
                if let Some(groups) = groups.as_mut() {
                    groups.push(self.gid);
                    groups.sort_unstable();
                    groups.dedup();
                }
                groups
            })
            .as_ref()
    }

    fn group_member(&self, gid: u32, groups: &[u32]) -> bool {
        self.gid == gid || groups.contains(&gid)
    }

    /// Root bypasses DAC, but an explicit DENY in an ACL still wins, matching
    /// the order in which a server would evaluate the entries.
    fn root(&self, node: &NamespaceInode, mask: u32) -> Option<bool> {
        if self.uid != 0 {
            return None;
        }
        let acl = node.nfs4_acl.as_ref()?;
        let groups = self.groups().map(Vec::as_slice).unwrap_or(&[]);
        (decide(acl, node.uid, node.gid, self.uid, groups, mask) != Decision::Deny).then_some(true)
    }

    fn posix(&self, node: &NamespaceInode, mask: u32) -> Result<bool> {
        // Traversal/ownership metadata maps onto the POSIX owner bit; data and
        // directory rights map onto read/write/execute respectively.
        // `DELETE` is not a right over the file itself in POSIX; it comes from
        // write access to the parent, which `Identity::delete` checks. Mapping
        // it onto the execute bit here would make an owner-only file
        // undeletable.
        // POSIX stat/getattr and ACL inspection do not require reading file data.
        let read = mask & (READ_DATA | READ_NAMED_ATTRS) != 0;
        let write = mask & (WRITE_DATA | APPEND_DATA | WRITE_ATTRIBUTES | DELETE_CHILD) != 0;
        let execute = mask & EXECUTE != 0;
        let mut right = 0;
        if read {
            right |= 0o4;
        }
        if write {
            right |= 0o2;
        }
        if execute {
            right |= 0o1;
        }
        if mask & (WRITE_OWNER | WRITE_ACL) != 0 && self.uid != node.uid {
            return Ok(false);
        }
        if right == 0 {
            return Ok(true);
        }
        let mode = node.mode & 0o777;
        if self.uid == node.uid {
            return Ok(mode & (right << 6) == right << 6);
        }
        let groups = self.groups().ok_or_else(|| {
            ArgosError::PermissionDenied("cannot authenticate supplementary groups".into())
        })?;
        if let Some(acl) = &node.posix_acl_access {
            return Ok(crate::acl::evaluate_posix_permissions(
                acl,
                node.uid,
                node.gid,
                node.mode,
                self.uid,
                groups,
                right as u16,
            ));
        }
        if self.group_member(node.gid, groups) {
            return Ok(mode & (right << 3) == right << 3);
        }
        Ok(mode & right == right)
    }

    pub fn check_request(req: &Request, node: &NamespaceInode, mask: u32) -> Result<()> {
        if mask == 0 {
            return Ok(());
        }
        Self::request(req).check(node, mask)
    }

    pub fn check(&self, node: &NamespaceInode, mask: u32) -> Result<()> {
        if mask == 0 {
            return Ok(());
        }
        let _ = self.uid;
        let Some(acl) = node.nfs4_acl.as_ref() else {
            // Root override applies only to the plain DAC path.
            if self.uid == 0 {
                if mask & EXECUTE != 0
                    && node.kind != NamespaceKind::Directory
                    && node.mode & 0o111 == 0
                {
                    return Err(ArgosError::PermissionDenied(
                        "regular file has no execute permission".into(),
                    ));
                }
                return Ok(());
            }
            return if self.posix(node, mask)? {
                Ok(())
            } else {
                Err(ArgosError::PermissionDenied(
                    "POSIX mode denies requested operation".into(),
                ))
            };
        };
        let groups = self.groups().ok_or_else(|| {
            ArgosError::PermissionDenied("cannot authenticate supplementary groups".into())
        })?;
        if self.root(node, mask) == Some(true) {
            return Ok(());
        }
        if decide(acl, node.uid, node.gid, self.uid, groups, mask) == Decision::Allow {
            Ok(())
        } else {
            Err(ArgosError::PermissionDenied(
                "ordered NFSv4 ACL denies requested operation".into(),
            ))
        }
    }

    /// Remove or replace an entry: the parent needs DELETE_CHILD and the victim
    /// needs DELETE, either granted by its ACL or by write access to its parent.
    pub fn delete(&self, parent: &NamespaceInode, target: &NamespaceInode) -> Result<()> {
        self.check(parent, EXECUTE)?;
        // Sticky directory: only the entry owner, the directory owner or root
        // may remove an entry.
        if self.uid != 0
            && parent.mode & 0o1000 != 0
            && self.uid != target.uid
            && self.uid != parent.uid
        {
            return Err(ArgosError::PermissionDenied(
                "sticky directory restricts entry removal".into(),
            ));
        }
        let parent_acl = parent.nfs4_acl.is_some();
        let target_acl = target.nfs4_acl.is_some();
        if !parent_acl && !target_acl {
            // Plain DAC: write (and execute) on the parent is the removal right.
            return if self.uid == 0 || self.posix(parent, WRITE_DATA)? {
                Ok(())
            } else {
                Err(ArgosError::PermissionDenied(
                    "POSIX mode denies entry removal".into(),
                ))
            };
        }
        let groups = self.groups().ok_or_else(|| {
            ArgosError::PermissionDenied("cannot authenticate supplementary groups".into())
        })?;
        let decision = |node: &NamespaceInode, mask| {
            node.nfs4_acl.as_ref().map_or(Decision::Unspecified, |acl| {
                decide(acl, node.uid, node.gid, self.uid, groups, mask)
            })
        };
        // An explicit DENY on either side is authoritative.
        if decision(target, DELETE) == Decision::Deny
            || decision(parent, DELETE_CHILD) == Decision::Deny
        {
            return Err(ArgosError::PermissionDenied("NFSv4 delete denied".into()));
        }
        if self.uid == 0
            || decision(parent, DELETE_CHILD) == Decision::Allow
            || decision(target, DELETE) == Decision::Allow
            || (!parent_acl && self.posix(parent, WRITE_DATA)?)
        {
            return Ok(());
        }
        Err(ArgosError::PermissionDenied("NFSv4 delete denied".into()))
    }

    /// Create a directory entry in `parent`.
    pub fn create(&self, parent: &NamespaceInode, kind: NamespaceKind) -> Result<()> {
        self.check(parent, EXECUTE)?;
        match kind {
            NamespaceKind::Directory => self.check(parent, APPEND_DATA),
            _ => self.check(parent, WRITE_DATA),
        }
    }
}

pub(super) fn open_mask(flags: i32) -> u32 {
    let mut mask = match flags & libc::O_ACCMODE {
        libc::O_WRONLY => 0,
        _ => READ_DATA,
    };
    if flags & libc::O_ACCMODE != libc::O_RDONLY {
        mask |= if flags & libc::O_APPEND != 0 {
            APPEND_DATA
        } else {
            WRITE_DATA
        };
    }
    if flags & libc::O_TRUNC != 0 {
        mask |= WRITE_DATA;
    }
    mask |= SYNCHRONIZE;
    mask
}

pub(crate) fn access_mask(mask: i32) -> u32 {
    (if mask & libc::R_OK != 0 { READ_DATA } else { 0 })
        | (if mask & libc::W_OK != 0 {
            WRITE_DATA
        } else {
            0
        })
        | (if mask & libc::X_OK != 0 { EXECUTE } else { 0 })
}

pub(super) fn xattr_mask(name: &str, write: bool) -> u32 {
    let acl = matches!(
        name,
        crate::acl::NFS4_ACL_XATTR
            | crate::acl::POSIX_ACL_ACCESS_XATTR
            | crate::acl::POSIX_ACL_DEFAULT_XATTR
    );
    match (acl, write) {
        (true, true) => WRITE_ACL,
        (true, false) => READ_ACL,
        (false, true) => WRITE_NAMED_ATTRS,
        (false, false) => READ_NAMED_ATTRS,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        storage::raw::managed_pool::ManagedPool,
        types::{BackendKind, Nfs4Ace, Nfs4AceType, Nfs4Acl},
    };

    fn node(mode: u32, acl: Option<Nfs4Acl>) -> NamespaceInode {
        NamespaceInode {
            id: 1,
            kind: NamespaceKind::File,
            mode,
            uid: 1000,
            gid: 1000,
            size: 0,
            allocated_sectors: 0,
            links: 1,
            parent: 1,
            subdirs: 0,
            atime_ns: 0,
            mtime_ns: 0,
            ctime_ns: 0,
            symlink: None,
            xattrs: Default::default(),
            rdev: 0,
            quota_limit: None,
            quota_used: 0,
            posix_acl_access: None,
            posix_acl_default: None,
            nfs4_acl: acl,
            boot_critical: false,
            storage_class: crate::types::StorageTier::Warm,
        }
    }

    #[test]
    fn ordered_acl_checks_groups_and_fail_closed_without_group_identity() {
        let dir = tempfile::tempdir().unwrap();
        let image = dir.path().join("acl.img");
        std::fs::File::create(&image)
            .unwrap()
            .set_len(96 * 1024 * 1024)
            .unwrap();
        let mut pool =
            ManagedPool::format(BackendKind::LoopBlock, &[image], 1, 0, "permissions").unwrap();
        let acl = Nfs4Acl {
            entries: vec![
                Nfs4Ace {
                    ace_type: Nfs4AceType::Deny,
                    principal: "gid:42".into(),
                    flags: vec![],
                    permissions: vec!["write-data".into()],
                },
                Nfs4Ace {
                    ace_type: Nfs4AceType::Allow,
                    principal: "EVERYONE@".into(),
                    flags: vec![],
                    permissions: vec!["all".into()],
                },
            ],
        };
        pool.fs
            .setxattr(
                "live",
                1,
                crate::acl::NFS4_ACL_XATTR,
                &serde_json::to_vec(&acl).unwrap(),
            )
            .unwrap();
        let node = pool.fs.stat("live", 1).unwrap();
        let member = Identity::fixed(1001, 1001, Some(vec![42, 1001]));
        assert!(member.check(&node, READ_DATA | EXECUTE).is_ok());
        assert!(member.check(&node, WRITE_DATA).is_err());
        assert!(member.check(&node, APPEND_DATA).is_ok());
        let unknown = Identity::fixed(1001, 1001, None);
        assert!(unknown.check(&node, READ_DATA).is_err());
    }

    #[test]
    fn acl_grants_override_denying_mode_bits_and_denies_override_grants() {
        // Mode 0 forbids everything for a non-owner, but the ACL allows reads.
        let allow_read = Nfs4Acl {
            entries: vec![Nfs4Ace {
                ace_type: Nfs4AceType::Allow,
                principal: "EVERYONE@".into(),
                flags: vec![],
                permissions: vec!["read-data".into()],
            }],
        };
        let n = node(0, Some(allow_read));
        let who = Identity::fixed(1001, 1001, Some(vec![1001]));
        assert!(who.check(&n, READ_DATA).is_ok());
        assert!(who.check(&n, WRITE_DATA).is_err());

        // Mode 0o777 would allow writes, but the ACL denies them.
        let deny_write = Nfs4Acl {
            entries: vec![
                Nfs4Ace {
                    ace_type: Nfs4AceType::Deny,
                    principal: "EVERYONE@".into(),
                    flags: vec![],
                    permissions: vec!["write-data".into()],
                },
                Nfs4Ace {
                    ace_type: Nfs4AceType::Allow,
                    principal: "EVERYONE@".into(),
                    flags: vec![],
                    permissions: vec!["all".into()],
                },
            ],
        };
        let n = node(0o777, Some(deny_write));
        assert!(who.check(&n, WRITE_DATA).is_err());
        assert!(who.check(&n, READ_DATA).is_ok());
    }

    #[test]
    fn nodes_without_acl_use_posix_dac_and_root_override() {
        let n = node(0o640, None);
        let owner = Identity::fixed(1000, 5, Some(vec![5]));
        assert!(owner.check(&n, READ_DATA | WRITE_DATA).is_ok());
        assert!(owner.check(&n, EXECUTE).is_err());
        let group = Identity::fixed(2000, 1000, Some(vec![1000]));
        assert!(group.check(&n, READ_DATA).is_ok());
        assert!(group.check(&n, WRITE_DATA).is_err());
        let other = Identity::fixed(2000, 2000, Some(vec![2000]));
        assert!(other.check(&n, READ_DATA).is_err());
        let root = Identity::fixed(0, 0, Some(vec![0]));
        assert!(root.check(&n, READ_DATA | WRITE_DATA).is_ok());
        assert!(root.check(&n, EXECUTE).is_err());
        let executable = node(0o641, None);
        assert!(root
            .check(&executable, READ_DATA | WRITE_DATA | EXECUTE)
            .is_ok());
        // An unauthenticated group list must not silently grant group access.
        let opaque = Identity::fixed(2000, 1000, None);
        assert!(opaque.check(&n, READ_DATA).is_err());
    }

    #[test]
    fn posix_metadata_access_and_named_acl_are_distinct_from_read_data() {
        let other = Identity::fixed(2000, 2000, Some(vec![2000]));
        let mut n = node(0o222, None);
        assert!(other.check(&n, READ_ATTRIBUTES).is_ok());
        assert!(other.check(&n, WRITE_DATA).is_ok());
        assert!(other.check(&n, READ_DATA).is_err());
        assert!(other.check(&n, WRITE_OWNER).is_err());
        assert!(other.check(&n, WRITE_ACL).is_err());
        n.mode = 0o640;
        n.posix_acl_access =
            Some(crate::acl::parse_posix_acl("u::rw-,u:2000:r--,g::---,m::r--,o::---").unwrap());
        assert!(other.check(&n, READ_DATA).is_ok());
        assert!(other.check(&n, WRITE_DATA).is_err());
        let unrelated = Identity::fixed(3000, 1000, Some(vec![1000]));
        assert!(unrelated.check(&n, READ_DATA).is_err());
    }

    #[test]
    fn execute_only_grant_and_inherited_directory_acl_authorize_correctly() {
        // An execute-only grant must allow traversal but deny reads; a naive
        // "any bit set means allow" implementation would leak the read.
        let acl = Nfs4Acl {
            entries: vec![Nfs4Ace {
                ace_type: Nfs4AceType::Allow,
                principal: "EVERYONE@".into(),
                flags: vec![],
                permissions: vec!["execute".into()],
            }],
        };
        let dir = node(0, Some(acl.clone()));
        let who = Identity::fixed(1001, 1001, Some(vec![1001]));
        assert!(who.check(&dir, EXECUTE).is_ok());
        assert!(who.check(&dir, READ_DATA).is_err());
        assert!(who.check(&dir, EXECUTE | READ_DATA).is_err());

        // An inherited ACE carries into a child without re-granting more.
        let inheriting = Nfs4Acl {
            entries: vec![Nfs4Ace {
                ace_type: Nfs4AceType::Allow,
                principal: "EVERYONE@".into(),
                flags: vec!["file-inherit".into(), "directory-inherit".into()],
                permissions: vec!["read-data".into()],
            }],
        };
        let child = inherited(&inheriting, false).expect("file inherits");
        let file = node(0, Some(child));
        assert!(who.check(&file, READ_DATA).is_ok());
        assert!(who.check(&file, WRITE_DATA).is_err());
    }

    #[test]
    fn sticky_directory_and_explicit_deny_govern_entry_removal() {
        let mut dir = node(0o1777, None);
        dir.kind = NamespaceKind::Directory;
        dir.uid = 1000;
        let mut victim = node(0o644, None);
        victim.uid = 1001;
        let owner = Identity::fixed(1001, 1001, Some(vec![1001]));
        assert!(owner.delete(&dir, &victim).is_ok());
        let other = Identity::fixed(2000, 2000, Some(vec![2000]));
        assert!(other.delete(&dir, &victim).is_err());

        // An explicit DENY on the parent wins even for a world-writable parent.
        dir.mode = 0o777;
        dir.nfs4_acl = Some(Nfs4Acl {
            entries: vec![Nfs4Ace {
                ace_type: Nfs4AceType::Deny,
                principal: "uid:2000".into(),
                flags: vec![],
                permissions: vec!["delete-child".into()],
            }],
        });
        assert!(other.delete(&dir, &victim).is_err());
    }
}
