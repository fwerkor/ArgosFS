//! Additional ordered ACL checks at managed FUSE operation boundaries.
//! Kernel POSIX DAC and sticky-bit enforcement remain mandatory.
use crate::{
    acl::nfs4::*,
    error::{ArgosError, Result},
    storage::raw::paged_metadata::objects::NamespaceInode,
};
use fuser::Request;

#[derive(Clone, Debug)]
pub(super) struct Identity {
    pub uid: u32,

    pub groups: Option<Vec<u32>>,
}
impl Identity {
    pub fn request(req: &Request) -> Self {
        use super::fusefs::credentials::{parse_status_groups_for_identity, read_proc_status};
        let groups = read_proc_status(req.pid())
            .and_then(|s| parse_status_groups_for_identity(&s, req.uid(), req.gid()))
            .map(|mut g| {
                g.push(req.gid());
                g.sort_unstable();
                g.dedup();
                g
            });
        Self {
            uid: req.uid(),
            groups,
        }
    }
    pub fn check_request(req: &Request, node: &NamespaceInode, mask: u32) -> Result<()> {
        if req.uid() == 0 || node.nfs4_acl.is_none() || mask == 0 {
            return Ok(());
        }
        Self::request(req).check(node, mask)
    }
    pub fn check(&self, node: &NamespaceInode, mask: u32) -> Result<()> {
        if self.uid == 0 || mask == 0 {
            return Ok(());
        }
        let Some(acl) = &node.nfs4_acl else {
            return Ok(());
        };
        let groups = self.groups.as_ref().ok_or_else(|| {
            ArgosError::PermissionDenied("cannot authenticate supplementary groups".into())
        })?;
        if allows(acl, node.uid, node.gid, self.uid, groups, mask) {
            Ok(())
        } else {
            Err(ArgosError::PermissionDenied(
                "ordered NFSv4 ACL denies requested operation".into(),
            ))
        }
    }
    pub fn delete(&self, parent: &NamespaceInode, target: &NamespaceInode) -> Result<()> {
        if self.uid == 0 {
            return Ok(());
        }
        self.check(parent, EXECUTE)?;
        if parent.nfs4_acl.is_none() && target.nfs4_acl.is_none() {
            return Ok(());
        }
        let groups = self.groups.as_ref().ok_or_else(|| {
            ArgosError::PermissionDenied("cannot authenticate supplementary groups".into())
        })?;
        let decision = |n: &NamespaceInode, mask| {
            n.nfs4_acl.as_ref().map_or(Decision::Unspecified, |acl| {
                decide(acl, n.uid, n.gid, self.uid, groups, mask)
            })
        };
        let p = decision(parent, DELETE_CHILD);
        let t = decision(target, DELETE);
        if p == Decision::Allow || t == Decision::Allow {
            Ok(())
        } else {
            Err(ArgosError::PermissionDenied("NFSv4 delete denied".into()))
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
    mask
}
pub(super) fn access_mask(mask: i32) -> u32 {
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
        let member = Identity {
            uid: 1001,
            groups: Some(vec![42, 1001]),
        };
        assert!(member.check(&node, READ_DATA | EXECUTE).is_ok());
        assert!(member.check(&node, WRITE_DATA).is_err());
        assert!(member.check(&node, APPEND_DATA).is_ok());
        let unknown = Identity {
            uid: 1001,
            groups: None,
        };
        assert!(unknown.check(&node, READ_DATA).is_err());
    }
}
