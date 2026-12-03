//! NFSv4 ordered discretionary ACL evaluation for local numeric identities.
//! Permission aliases follow the existing ArgosFS JSON ACL vocabulary.
use crate::error::{ArgosError, Result};
use crate::types::{Nfs4Ace, Nfs4AceType, Nfs4Acl};

pub const READ_DATA: u32 = 1 << 0;
pub const WRITE_DATA: u32 = 1 << 1;
pub const APPEND_DATA: u32 = 1 << 2;
pub const READ_NAMED_ATTRS: u32 = 1 << 3;
pub const WRITE_NAMED_ATTRS: u32 = 1 << 4;
pub const EXECUTE: u32 = 1 << 5;
pub const DELETE_CHILD: u32 = 1 << 6;
pub const READ_ATTRIBUTES: u32 = 1 << 7;
pub const WRITE_ATTRIBUTES: u32 = 1 << 8;
pub const DELETE: u32 = 1 << 9;
pub const READ_ACL: u32 = 1 << 10;
pub const WRITE_ACL: u32 = 1 << 11;
pub const WRITE_OWNER: u32 = 1 << 12;
pub const SYNCHRONIZE: u32 = 1 << 13;
pub const ALL: u32 = (1 << 14) - 1;

fn invalid() -> ArgosError {
    ArgosError::Invalid("invalid NFSv4 ACL".into())
}
fn flag(ace: &Nfs4Ace, name: &str) -> bool {
    ace.flags.iter().any(|f| f == name)
}
fn permission(p: &str) -> Option<u32> {
    Some(match p {
        "r" | "read" | "read-data" | "list-directory" => READ_DATA,
        "w" | "write" => WRITE_DATA | APPEND_DATA,
        "write-data" | "add-file" => WRITE_DATA,
        "append-data" | "add-subdirectory" => APPEND_DATA,
        "read-named-attrs" => READ_NAMED_ATTRS,
        "write-named-attrs" => WRITE_NAMED_ATTRS,
        "x" | "execute" => EXECUTE,
        "delete-child" => DELETE_CHILD,
        "read-attributes" => READ_ATTRIBUTES,
        "write-attributes" => WRITE_ATTRIBUTES,
        "delete" => DELETE,
        "read-acl" => READ_ACL,
        "write-acl" => WRITE_ACL,
        "write-owner" => WRITE_OWNER,
        "synchronize" => SYNCHRONIZE,
        "all" => ALL,
        _ => return None,
    })
}
fn mask(ace: &Nfs4Ace) -> u32 {
    ace.permissions
        .iter()
        .filter_map(|p| permission(p))
        .fold(0, |a, b| a | b)
}
pub fn validate(acl: &Nfs4Acl, directory: bool) -> Result<()> {
    if acl.entries.len() > 128 || serde_json::to_vec(acl)?.len() > 16384 {
        return Err(invalid());
    }
    for a in &acl.entries {
        let valid_principal = matches!(a.principal.as_str(), "OWNER@" | "GROUP@" | "EVERYONE@")
            || a.principal.split_once(':').is_some_and(|(prefix, id)| {
                matches!(prefix, "uid" | "gid")
                    && id.parse::<u32>().is_ok_and(|n| n.to_string() == id)
            });
        let inheritance = flag(a, "file-inherit") || flag(a, "directory-inherit");
        if !valid_principal
            || a.permissions.iter().any(|p| permission(p).is_none())
            || a.flags.iter().any(|f| {
                !matches!(
                    f.as_str(),
                    "file-inherit"
                        | "directory-inherit"
                        | "no-propagate-inherit"
                        | "inherit-only"
                        | "inherited"
                        | "identifier-group"
                )
            })
            || !directory && inheritance
            || !inheritance && (flag(a, "inherit-only") || flag(a, "no-propagate-inherit"))
            || flag(a, "identifier-group")
                && !(a.principal == "GROUP@" || a.principal.starts_with("gid:"))
        {
            return Err(invalid());
        }
    }
    Ok(())
}
fn matches(a: &Nfs4Ace, owner: u32, group: u32, uid: u32, gids: &[u32]) -> bool {
    match a.principal.as_str() {
        "OWNER@" => uid == owner,
        "GROUP@" => gids.contains(&group),
        "EVERYONE@" => true,
        p => {
            p.strip_prefix("uid:").and_then(|n| n.parse::<u32>().ok()) == Some(uid)
                || p.strip_prefix("gid:")
                    .and_then(|n| n.parse::<u32>().ok())
                    .is_some_and(|g| gids.contains(&g))
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision {
    Allow,
    Deny,
    Unspecified,
}
pub fn decide(
    acl: &Nfs4Acl,
    owner: u32,
    group: u32,
    uid: u32,
    gids: &[u32],
    requested: u32,
) -> Decision {
    let mut remaining = requested;
    for a in &acl.entries {
        if flag(a, "inherit-only") || !matches(a, owner, group, uid, gids) {
            continue;
        }
        let affected = mask(a) & remaining;
        if affected == 0 {
            continue;
        }
        match a.ace_type {
            Nfs4AceType::Deny => return Decision::Deny,
            Nfs4AceType::Allow => remaining &= !affected,
        }
        if remaining == 0 {
            return Decision::Allow;
        }
    }
    if remaining == 0 {
        Decision::Allow
    } else {
        Decision::Unspecified
    }
}
pub fn allows(
    acl: &Nfs4Acl,
    owner: u32,
    group: u32,
    uid: u32,
    gids: &[u32],
    requested: u32,
) -> bool {
    decide(acl, owner, group, uid, gids, requested) == Decision::Allow
}
pub fn inherited(acl: &Nfs4Acl, directory: bool) -> Option<Nfs4Acl> {
    let mut entries = Vec::new();
    for a in &acl.entries {
        let fi = flag(a, "file-inherit");
        let di = flag(a, "directory-inherit");
        let np = flag(a, "no-propagate-inherit");
        let inherits = if directory { di || fi && !np } else { fi };
        if !inherits {
            continue;
        }
        let mut a = a.clone();
        a.flags.retain(|f| f != "inherit-only" && f != "inherited");
        if !directory || np {
            a.flags.retain(|f| {
                !matches!(
                    f.as_str(),
                    "file-inherit" | "directory-inherit" | "no-propagate-inherit"
                )
            });
        }
        if directory && !di {
            a.flags.push("inherit-only".into());
        }
        a.flags.push("inherited".into());
        entries.push(a);
    }
    (!entries.is_empty()).then_some(Nfs4Acl { entries })
}

#[cfg(test)]
mod tests {
    use super::*;
    fn ace(ty: Nfs4AceType, principal: &str, flags: &[&str], permissions: &[&str]) -> Nfs4Ace {
        Nfs4Ace {
            ace_type: ty,
            principal: principal.into(),
            flags: flags.iter().map(|s| (*s).into()).collect(),
            permissions: permissions.iter().map(|s| (*s).into()).collect(),
        }
    }
    #[test]
    fn ordered_masks_and_inheritance() {
        let acl = Nfs4Acl {
            entries: vec![
                ace(
                    Nfs4AceType::Deny,
                    "uid:123",
                    &["file-inherit", "directory-inherit"],
                    &["write-data"],
                ),
                ace(
                    Nfs4AceType::Allow,
                    "gid:42",
                    &["file-inherit", "directory-inherit"],
                    &["read-data", "append-data", "write-data"],
                ),
                ace(
                    Nfs4AceType::Allow,
                    "EVERYONE@",
                    &["file-inherit", "inherit-only"],
                    &["read-acl"],
                ),
            ],
        };
        validate(&acl, true).unwrap();
        assert!(allows(&acl, 1, 2, 123, &[42], APPEND_DATA | READ_DATA));
        assert!(!allows(&acl, 1, 2, 123, &[42], WRITE_DATA | APPEND_DATA));
        assert!(!allows(&acl, 1, 2, 123, &[42], READ_ACL));
        let directory = inherited(&acl, true).unwrap();
        validate(&directory, true).unwrap();
        assert!(!allows(&directory, 1, 2, 123, &[42], READ_ACL));
        let file = inherited(&directory, false).unwrap();
        validate(&file, false).unwrap();
        assert!(allows(&file, 1, 2, 123, &[42], READ_ACL));
        assert!(!allows(&file, 1, 2, 123, &[42], WRITE_DATA));
        let reversed = Nfs4Acl {
            entries: acl.entries.iter().rev().cloned().collect(),
        };
        assert!(allows(&reversed, 1, 2, 123, &[42], WRITE_DATA));
        let np = Nfs4Acl {
            entries: vec![ace(
                Nfs4AceType::Allow,
                "EVERYONE@",
                &["directory-inherit", "no-propagate-inherit"],
                &["delete-child"],
            )],
        };
        let child = inherited(&np, true).unwrap();
        assert!(allows(&child, 1, 2, 123, &[], DELETE_CHILD));
        assert!(inherited(&child, true).is_none());
    }
}
