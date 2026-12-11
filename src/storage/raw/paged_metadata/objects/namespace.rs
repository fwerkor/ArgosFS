//! Replica-neutral immutable namespace tree sharing the object graph's
//! lifecycle and certified transactions. Namespace and Block roots are
//! published together in a single View record.
use super::edit::Edit;
use super::*;
pub(super) mod quota;

pub type DirectoryPage = (Vec<(Vec<u8>, u64)>, bool);

const NS_FANOUT: usize = 16;
const NS_HEIGHT: u8 = 16;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum NamespaceKind {
    Directory,
    File,
    Symlink,
    Fifo,
    CharDevice,
    BlockDevice,
    Socket,
}
impl NamespaceKind {
    pub fn from_special_mode(mode: u32) -> Result<Self> {
        match mode & libc::S_IFMT {
            libc::S_IFIFO => Ok(Self::Fifo),
            libc::S_IFCHR => Ok(Self::CharDevice),
            libc::S_IFBLK => Ok(Self::BlockDevice),
            libc::S_IFSOCK => Ok(Self::Socket),
            _ => Err(invalid("unsupported special inode mode")),
        }
    }
    pub fn is_special(self) -> bool {
        matches!(
            self,
            Self::Fifo | Self::CharDevice | Self::BlockDevice | Self::Socket
        )
    }
    pub fn is_device(self) -> bool {
        matches!(self, Self::CharDevice | Self::BlockDevice)
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct NamespaceInode {
    pub id: u64,
    pub kind: NamespaceKind,
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub size: u64,
    /// Derived from authenticated Block root; never part of the namespace wire.
    #[serde(skip)]
    pub allocated_sectors: u64,
    pub links: u64,
    pub parent: u64,
    pub subdirs: u64,
    pub atime_ns: u64,
    pub mtime_ns: u64,
    pub ctime_ns: u64,
    pub symlink: Option<Vec<u8>>,
    pub xattrs: BTreeMap<String, Vec<u8>>,
    pub rdev: u32,
    pub quota_limit: Option<u64>,
    pub quota_used: u64,
    pub posix_acl_access: Option<crate::types::PosixAcl>,
    pub posix_acl_default: Option<crate::types::PosixAcl>,
    #[serde(default)]
    pub nfs4_acl: Option<crate::types::Nfs4Acl>,
    pub boot_critical: bool,
    pub storage_class: crate::types::StorageTier,
}

pub(super) fn now_ns() -> u64 {
    #[cfg(feature = "atest-clock")]
    if let Some(seconds) = crate::util::atest_clock() {
        return seconds.saturating_mul(1_000_000_000);
    }
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos()
        .min(u64::MAX as u128) as u64
}
impl NamespaceInode {
    pub(in crate::storage::raw::paged_metadata) fn workset_charge(&self) -> usize {
        let mut bytes = std::mem::size_of::<Self>() + 256;
        bytes = bytes.saturating_add(self.symlink.as_ref().map_or(0, Vec::capacity));
        for (name, value) in &self.xattrs {
            bytes = bytes
                .saturating_add(name.capacity())
                .saturating_add(value.capacity())
                .saturating_add(128);
        }
        for acl in [&self.posix_acl_access, &self.posix_acl_default]
            .into_iter()
            .flatten()
        {
            bytes = bytes.saturating_add(
                acl.entries
                    .capacity()
                    .saturating_mul(std::mem::size_of::<crate::types::PosixAclEntry>()),
            );
        }
        if let Some(acl) = &self.nfs4_acl {
            bytes = bytes.saturating_add(
                acl.entries
                    .capacity()
                    .saturating_mul(std::mem::size_of::<crate::types::Nfs4Ace>()),
            );
            for ace in &acl.entries {
                bytes = bytes.saturating_add(ace.principal.capacity());
                for items in [&ace.flags, &ace.permissions] {
                    bytes = bytes.saturating_add(
                        items
                            .capacity()
                            .saturating_mul(std::mem::size_of::<String>()),
                    );
                    for item in items {
                        bytes = bytes.saturating_add(item.capacity());
                    }
                }
            }
        }
        bytes
    }

    pub fn nlink(&self) -> u64 {
        if self.links == 0 {
            return 0;
        }
        if self.kind == NamespaceKind::Directory {
            2u64.saturating_add(self.subdirs)
        } else {
            self.links
        }
    }
    fn valid(&self) -> bool {
        self.quota_limit.map_or(self.quota_used == 0, |limit| {
            self.kind == NamespaceKind::Directory && self.quota_used <= limit
        }) && (self.kind.is_device() || self.rdev == 0)
            && self.posix_acl_access.as_ref().is_none_or(|acl| {
                self.kind != NamespaceKind::Symlink
                    && acl.entries.len() <= 128
                    && crate::acl::validate_posix_acl(acl).is_ok()
                    && crate::acl::mode_from_access_acl(acl, self.mode) == self.mode
            })
            && self.posix_acl_default.as_ref().is_none_or(|acl| {
                self.kind == NamespaceKind::Directory
                    && acl.entries.len() <= 128
                    && crate::acl::validate_posix_acl(acl).is_ok()
            })
            && self.nfs4_acl.as_ref().is_none_or(|acl| {
                crate::acl::nfs4::validate(acl, self.kind == NamespaceKind::Directory).is_ok()
            })
            && self.id != 0
            && self.parent != 0
            && match self.kind {
                NamespaceKind::Directory => {
                    self.size == 0
                        && self.symlink.is_none()
                        && self.links <= 1
                        && (self.links != 0 || self.subdirs == 0)
                }
                NamespaceKind::File => self.subdirs == 0 && self.symlink.is_none(),
                NamespaceKind::Fifo
                | NamespaceKind::CharDevice
                | NamespaceKind::BlockDevice
                | NamespaceKind::Socket => {
                    self.size == 0 && self.subdirs == 0 && self.symlink.is_none()
                }
                NamespaceKind::Symlink => {
                    self.subdirs == 0
                        && self.symlink.as_ref().is_some_and(|v| {
                            !v.is_empty()
                                && v.len() <= 4096
                                && !v.contains(&0)
                                && self.size == v.len() as u64
                        })
                }
            }
            && self.xattrs.len() <= 32
            && self.xattrs.iter().all(|(k, v)| {
                valid_xattr(k)
                    && v.len() <= 4096
                    && (k != SECURITY_CAPABILITY
                        || self.kind == NamespaceKind::File && valid_capability(v))
            })
            && self
                .xattrs
                .iter()
                .map(|(k, v)| k.len() + v.len())
                .sum::<usize>()
                <= 16384
    }
}
impl NamespaceInode {
    pub fn has_xattr(&self, name: &str) -> bool {
        match name {
            crate::acl::POSIX_ACL_ACCESS_XATTR => self.posix_acl_access.is_some(),
            crate::acl::POSIX_ACL_DEFAULT_XATTR => self.posix_acl_default.is_some(),
            crate::acl::NFS4_ACL_XATTR => self.nfs4_acl.is_some(),
            _ => self.xattrs.contains_key(name),
        }
    }
    pub(super) fn chmod(&mut self, mode: u32) {
        self.mode = mode & 0o7777;
        if let Some(acl) = &mut self.posix_acl_access {
            crate::acl::apply_mode_to_access_acl(acl, self.mode);
        }
    }
}
pub(super) fn inherited_acl(
    parent: &NamespaceInode,
    kind: NamespaceKind,
    mode: u32,
    umask: u32,
) -> (
    u32,
    Option<crate::types::PosixAcl>,
    Option<crate::types::PosixAcl>,
) {
    use crate::types::PosixAclTag::*;
    if kind == NamespaceKind::Symlink {
        return (mode & 0o7777, None, None);
    }
    let Some(default) = &parent.posix_acl_default else {
        return (mode & !umask & 0o7777, None, None);
    };
    let mut access = default.clone();
    let has_mask = access.entries.iter().any(|e| e.tag == Mask);
    for entry in &mut access.entries {
        let bits = match entry.tag {
            UserObj => Some((mode >> 6) & 7),
            Mask => Some((mode >> 3) & 7),
            GroupObj if !has_mask => Some((mode >> 3) & 7),
            Other => Some(mode & 7),
            _ => None,
        };
        if let Some(bits) = bits {
            entry.perms &= bits as u16;
        }
    }
    let mode = crate::acl::mode_from_access_acl(&access, mode & 0o7777);
    (
        mode,
        Some(access),
        (kind == NamespaceKind::Directory).then(|| default.clone()),
    )
}
pub(super) const SECURITY_CAPABILITY: &str = "security.capability";
pub(super) fn valid_capability(value: &[u8]) -> bool {
    let Some(header) = value.get(..4) else {
        return false;
    };
    let magic = u32::from_le_bytes(header.try_into().unwrap());
    let size = match magic & 0xff00_0000 {
        0x0100_0000 => 12,
        0x0200_0000 => 20,
        0x0300_0000 => 24,
        _ => return false,
    };
    magic & 0x00ff_fffe == 0 && value.len() == size
}
pub(super) fn valid_xattr(name: &str) -> bool {
    name == SECURITY_CAPABILITY
        || name.starts_with("user.")
            && name.len() > 5
            && name.len() <= 255
            && !name.contains(char::from(0))
}

#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
pub(super) enum NsKey {
    Inode(u64),
    Entry(u64, Vec<u8>),
    Orphan(u64),
    QuotaMember(u64, u64),
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(super) enum NsValue {
    Inode(Box<NamespaceInode>),
    Entry(u64),
    Orphan,
    QuotaMember(u64),
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(super) struct NsRef {
    id: u64,
    digest: [u8; 32],
    min: NsKey,
    max: NsKey,
    level: u8,
    records: u64,
}

/// Four locality hints (one per key class), bound to an exact visible
/// authenticated root. These are navigation hints, not authorization or
/// inode caches. The destination leaf is still verified on every hit.
#[derive(Default)]
pub(super) struct ReadHints {
    root: Option<(u64, NsRef)>,
    leaves: [Option<NsRef>; 4],
}

impl ReadHints {
    fn select(&mut self, revision: u64, root: &NsRef) {
        if !self
            .root
            .as_ref()
            .is_some_and(|(r, p)| *r == revision && p == root)
        {
            self.root = Some((revision, root.clone()));
            self.leaves = Default::default();
        }
    }
    fn slot(key: &NsKey) -> usize {
        match key {
            NsKey::Inode(_) => 0,
            NsKey::Entry(..) => 1,
            NsKey::Orphan(_) => 2,
            NsKey::QuotaMember(..) => 3,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
enum NsBody {
    Leaf(Vec<(NsKey, NsValue)>),
    Branch(Vec<NsRef>),
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(super) struct NsNode {
    body: NsBody,
    #[serde(skip)]
    refs: u64,
}

pub(super) fn attach_ledger(id: u64, node: &mut NsNode, ledger: NodeLedger<NsRef>) -> Result<()> {
    if ledger.refs == 0 || node.body.descriptor(id)? != ledger.pointer {
        return Err(corrupt("namespace ownership ledger identity mismatch"));
    }
    node.refs = ledger.refs;
    Ok(())
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(super) struct NsRetired {
    pub root: NsRef,
    pub eligible_after: u64,
}

pub(super) fn node_key(id: u64) -> TypedKey {
    let mut suffix = vec![b'S'];
    suffix.extend_from_slice(&id.to_be_bytes());
    key(NODE, &suffix)
}

pub(super) fn node_ref_key(id: u64) -> TypedKey {
    let mut suffix = [0; 9];
    suffix[0] = b'S';
    suffix[1..].copy_from_slice(&id.to_be_bytes());
    key(NODE_REF, &suffix)
}

pub(super) fn node_id(bytes: &[u8]) -> Result<u64> {
    if bytes.len() != 9 || bytes[0] != b'S' {
        return Err(corrupt("invalid namespace node key"));
    }
    Ok(u64::from_be_bytes(bytes[1..].try_into().unwrap()))
}

pub(super) fn name_valid(name: &[u8]) -> bool {
    !name.is_empty()
        && name.len() <= 255
        && name != b"."
        && name != b".."
        && !name.contains(&0)
        && !name.contains(&b'/')
}

pub(super) fn validate_name(name: &[u8]) -> Result<()> {
    if name.len() > 255 {
        return Err(ArgosError::NameTooLong("directory entry".into()));
    }
    if !name_valid(name) {
        return Err(invalid("invalid directory entry name"));
    }
    Ok(())
}

impl NsBody {
    fn descriptor(&self, id: u64) -> Result<NsRef> {
        self.descriptor_from_canonical(id, &canonical_binary(self)?)
    }

    fn descriptor_from_canonical(&self, id: u64, bytes: &[u8]) -> Result<NsRef> {
        let (min, max, level, records) = match self {
            Self::Leaf(entries) => {
                if entries.is_empty()
                    || entries.len() > NS_FANOUT
                    || entries.windows(2).any(|p| p[0].0 >= p[1].0)
                {
                    return Err(corrupt("invalid namespace leaf order"));
                }
                for (key, value) in entries {
                    match (key, value) {
                        (NsKey::Inode(id), NsValue::Inode(inode))
                            if *id == inode.id && inode.valid() => {}
                        (NsKey::Entry(parent, name), NsValue::Entry(child))
                            if *parent != 0 && *child != 0 && name_valid(name) => {}
                        (NsKey::Orphan(id), NsValue::Orphan) if *id > 1 => {}
                        (NsKey::QuotaMember(file, root), NsValue::QuotaMember(count))
                            if *file > 1 && *root > 0 && *count > 0 => {}
                        _ => return Err(corrupt("invalid namespace key/value")),
                    }
                }
                (
                    entries[0].0.clone(),
                    entries.last().unwrap().0.clone(),
                    0,
                    entries.len() as u64,
                )
            }
            Self::Branch(children) => {
                if children.is_empty()
                    || children.len() > NS_FANOUT
                    || children.iter().any(|c| {
                        c.id == 0 || c.min > c.max || c.records == 0 || c.level != children[0].level
                    })
                    || children.windows(2).any(|p| p[0].max >= p[1].min)
                {
                    return Err(corrupt("invalid namespace branch"));
                }
                (
                    children[0].min.clone(),
                    children.last().unwrap().max.clone(),
                    children[0]
                        .level
                        .checked_add(1)
                        .filter(|l| *l <= NS_HEIGHT)
                        .ok_or_else(|| corrupt("namespace height exhausted"))?,
                    children.iter().try_fold(0u64, |n, c| {
                        n.checked_add(c.records)
                            .ok_or_else(|| corrupt("namespace rank overflow"))
                    })?,
                )
            }
        };
        let digest = crate::util::digest_parts(&[
            b"ArgosFS/NamespaceNode/binary-v1\0",
            &id.to_be_bytes(),
            bytes,
        ]);
        Ok(NsRef {
            id,
            digest,
            min,
            max,
            level,
            records,
        })
    }
}

/// Build the namespace root. It belongs to the identity that formatted the
/// pool: a root owned by uid 0 with mode 0755 is unusable on a mount opened by
/// an unprivileged user, which cannot create anything in it.
pub(super) fn initial_root(uid: u32, gid: u32) -> Result<(NsRef, NsNode)> {
    let inode = NamespaceInode {
        id: 1,
        kind: NamespaceKind::Directory,
        mode: 0o755,
        uid,
        gid,
        size: 0,
        allocated_sectors: 0,
        links: 1,
        parent: 1,
        subdirs: 0,
        atime_ns: now_ns(),
        mtime_ns: now_ns(),
        ctime_ns: now_ns(),
        symlink: None,
        xattrs: BTreeMap::new(),
        rdev: 0,
        quota_limit: None,
        quota_used: 0,
        posix_acl_access: None,
        posix_acl_default: None,
        nfs4_acl: None,
        boot_critical: true,
        storage_class: crate::types::StorageTier::Warm,
    };
    let body = NsBody::Leaf(vec![(NsKey::Inode(1), NsValue::Inode(Box::new(inode)))]);
    let ptr = body.descriptor(2)?;
    Ok((ptr, NsNode { body, refs: 1 }))
}

impl Edit<'_> {
    fn ns_ledger(&self, ptr: &NsRef) -> Result<NodeLedger<NsRef>> {
        let ledger = self.load_ledger(node_ref_key(ptr.id), &self.namespace_ledgers)?;
        if ledger.pointer != *ptr {
            return Err(corrupt("namespace ledger identity mismatch"));
        }
        Ok(ledger)
    }
    fn ns_shared_body(&self, ptr: &NsRef) -> Result<std::sync::Arc<NsNode>> {
        let key = node_key(ptr.id);
        let (actual, node) = if let Some(verified) = self.local_verified(&key)? {
            verified
        } else if self.has_local_change(&key) {
            let node: NsNode = self.require(key)?;
            (node.body.descriptor(ptr.id)?, std::sync::Arc::new(node))
        } else {
            self.tree.cached_verified(key, |bytes| {
                let node: NsNode = decode_record(bytes)?;
                Ok((node.body.descriptor(ptr.id)?, std::sync::Arc::new(node)))
            })?
        };
        if actual != *ptr {
            return Err(corrupt("namespace node identity mismatch"));
        }
        Ok(node)
    }

    fn ns_shared_node(&self, ptr: &NsRef) -> Result<(std::sync::Arc<NsNode>, u64)> {
        let ledger = self.ns_ledger(ptr)?;
        Ok((self.ns_shared_body(ptr)?, ledger.refs))
    }

    fn ns_node(&self, ptr: &NsRef) -> Result<NsNode> {
        let (node, refs) = self.ns_shared_node(ptr)?;
        let mut node = (*node).clone();
        node.refs = refs;
        Ok(node)
    }

    pub(super) fn ns_add_ref(&mut self, ptr: &NsRef) -> Result<()> {
        let ledger = self.ns_ledger(ptr)?;
        let refs = ledger
            .refs
            .checked_add(1)
            .ok_or_else(|| corrupt("namespace reference overflow"))?;
        Self::change_ledger(
            &mut self.namespace_ledgers,
            node_ref_key(ptr.id),
            ledger,
            refs,
        );
        Ok(())
    }
    pub(super) fn ns_retire(&mut self, root: NsRef) -> Result<()> {
        // An intermediate COW root has never been visible to any
        // certified reader; there is no recovery generation to pin.
        if self.is_new_id(root.id) {
            return self.ns_release(&root);
        }

        let id = self.id()?;
        let eligible_after = self
            .tree
            .txid()
            .checked_add(2)
            .ok_or_else(|| corrupt("namespace retirement epoch overflow"))?;
        self.put(
            retirement_key(b'S', id),
            &NsRetired {
                root,
                eligible_after,
            },
        )
    }
    pub(super) fn ns_release(&mut self, ptr: &NsRef) -> Result<()> {
        self.ns_release_bounded(ptr, &mut 0)
    }
    // Once a retired root passes its generation barrier, release outgoing
    // edges in the same certified edit. Shared descendants retain their
    // other references; the previous physical root remains intact.
    // Bound the descent and enqueue any edges beyond this budget.
    pub(super) fn ns_release_bounded(&mut self, ptr: &NsRef, budget: &mut usize) -> Result<()> {
        let ledger = self.ns_ledger(ptr)?;
        let refs = ledger
            .refs
            .checked_sub(1)
            .ok_or_else(|| corrupt("namespace reference underflow"))?;
        if refs > 0 {
            Self::change_ledger(
                &mut self.namespace_ledgers,
                node_ref_key(ptr.id),
                ledger,
                refs,
            );
            return Ok(());
        }
        let node = self.ns_shared_body(ptr)?;
        let transient = self.is_new_id(ptr.id);
        if transient {
            self.discard_new(node_key(ptr.id), ptr.id)?;
            self.discard_new(node_ref_key(ptr.id), ptr.id)?;
        } else {
            self.remove(node_key(ptr.id));
            self.remove(node_ref_key(ptr.id));
        }
        if let NsBody::Branch(children) = &node.body {
            for child in children {
                if transient {
                    // This edge never belonged to a certified parent.
                    self.ns_release(child)?;
                } else if *budget > 0 {
                    *budget -= 1;
                    self.ns_release_bounded(child, budget)?;
                } else {
                    self.ns_retire(child.clone())?;
                }
            }
        }
        Ok(())
    }
    fn ns_create(&mut self, body: NsBody) -> Result<NsRef> {
        self.ns_create_transferring(body, &[], None)
    }

    /// A transferred edge is the exact same authenticated pointer from an
    /// exclusive, never-certified parent that this edit consumes. The
    /// caller must discard that parent; the child count is unchanged.
    fn ns_create_transferring(
        &mut self,
        body: NsBody,
        transferred: &[bool],
        reuse: Option<u64>,
    ) -> Result<NsRef> {
        let id = if let Some(id) = reuse {
            if !self.is_new_id(id) {
                return Err(corrupt("cannot replace certified namespace node"));
            }
            // The old incoming edge has been consumed by the caller.
            // Replace its descriptor/count atomically in this private edit.
            self.namespace_ledgers.remove(&node_ref_key(id));
            id
        } else {
            self.id()?
        };
        let bytes = canonical_binary(&body)?;
        let ptr = body.descriptor_from_canonical(id, &bytes)?;
        if let NsBody::Branch(children) = &body {
            if !transferred.is_empty() && transferred.len() != children.len() {
                return Err(corrupt("namespace transfer mask mismatch"));
            }
            for (index, child) in children.iter().enumerate() {
                if !transferred.get(index).copied().unwrap_or(false) {
                    self.ns_add_ref(child)?;
                }
            }
        } else if !transferred.is_empty() {
            return Err(corrupt("namespace transfer on leaf"));
        }
        let record = encode_binary_payload(bytes)?;
        let node = std::sync::Arc::new(NsNode { body, refs: 0 });
        self.put_verified(node_key(id), record, (ptr.clone(), node));
        self.put_ledger(
            node_ref_key(id),
            NodeLedger {
                pointer: ptr.clone(),
                refs: 0,
            },
        )?;
        Ok(ptr)
    }
    fn ns_parts(&mut self, body: NsBody) -> Result<Vec<NsRef>> {
        match body {
            NsBody::Leaf(mut entries) => {
                if entries.is_empty() {
                    return Ok(Vec::new());
                }
                let right = if entries.len() > NS_FANOUT {
                    Some(entries.split_off(entries.len() / 2))
                } else {
                    None
                };
                let mut out = vec![self.ns_create(NsBody::Leaf(entries))?];
                if let Some(right) = right {
                    out.push(self.ns_create(NsBody::Leaf(right))?);
                }
                Ok(out)
            }
            NsBody::Branch(mut children) => {
                if children.is_empty() {
                    return Ok(Vec::new());
                }
                let right = if children.len() > NS_FANOUT {
                    Some(children.split_off(children.len() / 2))
                } else {
                    None
                };
                let mut out = vec![self.ns_create(NsBody::Branch(children))?];
                if let Some(right) = right {
                    out.push(self.ns_create(NsBody::Branch(right))?);
                }
                Ok(out)
            }
        }
    }
    fn ns_update(
        &mut self,
        root: &NsRef,
        key: NsKey,
        value: Option<NsValue>,
    ) -> Result<Vec<NsRef>> {
        let node = self.ns_node(root)?;
        if node.refs == 0 {
            return Err(corrupt("unowned namespace node"));
        }
        match node.body {
            NsBody::Leaf(mut entries) => {
                match (entries.binary_search_by(|(k, _)| k.cmp(&key)), value) {
                    (Ok(i), Some(value)) if entries[i].1 == value => return Ok(vec![root.clone()]),
                    (Ok(i), Some(value)) => entries[i].1 = value,
                    (Ok(i), None) => {
                        entries.remove(i);
                    }
                    (Err(i), Some(value)) => entries.insert(i, (key, value)),
                    (Err(_), None) => return Ok(vec![root.clone()]),
                }
                self.ns_parts(NsBody::Leaf(entries))
            }
            NsBody::Branch(mut children) => {
                let index = children
                    .partition_point(|child| child.max < key)
                    .min(children.len() - 1);
                let child = children[index].clone();
                if value.is_none() && (key < child.min || key > child.max) {
                    return Ok(vec![root.clone()]);
                }
                let changed = self.ns_update(&child, key, value)?;
                if changed.as_slice() == std::slice::from_ref(&child) {
                    return Ok(vec![root.clone()]);
                }
                children.splice(index..index + 1, changed);
                self.ns_parts(NsBody::Branch(children))
            }
        }
    }
    // Merge a sorted update set into touched leaves only. Unlike
    // repeated single-key COW, each affected branch is rebuilt once.
    fn ns_batch_update(
        &mut self,
        root: &NsRef,
        updates: &[(NsKey, NsValue)],
        may_consume: bool,
    ) -> Result<(Vec<NsRef>, bool)> {
        if updates.is_empty() {
            return Ok((vec![root.clone()], false));
        }
        let node = self.ns_node(root)?;
        if node.refs == 0 {
            return Err(corrupt("unowned batch namespace node"));
        }
        // Only an incoming edge that will be removed by the caller can be
        // consumed. The monotonic lifecycle bound excludes every node
        // reachable from either certified recovery root. The count excludes
        // shared in-flight ownership. On error the whole edit is discarded.
        let consume = may_consume && self.is_new_id(root.id) && node.refs == 1;
        let roots = match node.body {
            NsBody::Leaf(entries) => {
                // Both inputs are sorted; move retained records once.
                // A BTreeMap reconstruction and chunk cloning are redundant.
                let mut old = entries.into_iter().peekable();
                let mut new = updates.iter().peekable();
                let mut merged = Vec::with_capacity(old.len() + new.len());
                while let (Some((left, _)), Some((right, _))) = (old.peek(), new.peek()) {
                    match left.cmp(right) {
                        std::cmp::Ordering::Less => merged.push(old.next().unwrap()),
                        std::cmp::Ordering::Greater => merged.push(new.next().unwrap().clone()),
                        std::cmp::Ordering::Equal => {
                            if matches!(right, NsKey::Entry(..)) {
                                return Err(ArgosError::AlreadyExists("directory entry".into()));
                            }
                            old.next();
                            merged.push(new.next().unwrap().clone());
                        }
                    }
                }
                merged.extend(old);
                merged.extend(new.cloned());
                let mut merged = merged.into_iter();
                let mut roots = Vec::new();
                while merged.len() != 0 {
                    let part = merged.by_ref().take(NS_FANOUT).collect();
                    let reuse = (consume && roots.is_empty()).then_some(root.id);
                    roots.push(self.ns_create_transferring(NsBody::Leaf(part), &[], reuse)?);
                }
                roots
            }
            NsBody::Branch(children) => {
                let mut output = Vec::new();
                let mut released = Vec::new();
                let mut remaining = updates;
                let count = children.len();
                for (i, child) in children.iter().enumerate() {
                    let n = if i + 1 == count {
                        remaining.len()
                    } else {
                        remaining.partition_point(|(key, _)| key <= &child.max)
                    };
                    if n == 0 {
                        // Transfer an unchanged outgoing edge only when the
                        // old parent is consumed. Otherwise create a new edge.
                        output.push((child.clone(), consume));
                    } else {
                        let (next, consumed) =
                            self.ns_batch_update(child, &remaining[..n], consume)?;
                        if consume && !consumed {
                            released.push(child.clone());
                        }
                        output.extend(next.into_iter().map(|ptr| (ptr, false)));
                    }
                    remaining = &remaining[n..];
                }
                let mut roots = Vec::new();
                let mut output = output.into_iter();
                while output.len() != 0 {
                    let (children, mask): (Vec<_>, Vec<_>) =
                        output.by_ref().take(NS_FANOUT).unzip();
                    let reuse = (consume && roots.is_empty()).then_some(root.id);
                    roots.push(self.ns_create_transferring(
                        NsBody::Branch(children),
                        &mask,
                        reuse,
                    )?);
                }
                // New edges are established first, so releasing a replaced
                // child cannot prematurely free any retained descendants.
                for child in released {
                    self.ns_release(&child)?;
                }
                roots
            }
        };
        // A consumed node's ID now belongs to the first replacement;
        // all incoming/outgoing edges are updated in this private edit.
        // No previous descriptor for that ID has been certified.
        Ok((roots, consume))
    }
    /// Stage replacement of an existing regular inode. No key is added or
    /// removed: directory rank and traversal remain canonical. Point reads
    /// consult this workset before the persistent namespace tree.
    pub(super) fn stage_file_inode(&mut self, view: &str, inode: NamespaceInode) -> Result<()> {
        if !self.tree.deferred() || inode.kind != NamespaceKind::File {
            return set_inode(self, view, inode);
        }
        if !inode.valid() {
            return Err(corrupt("invalid staged inode"));
        }
        if !self.view(view)?.writable {
            return Err(ArgosError::PermissionDenied(
                "immutable namespace view".into(),
            ));
        }
        let key = NsKey::Inode(inode.id);
        if !matches!(self.ns_get(view, &key)?, Some(NsValue::Inode(_))) {
            return Err(corrupt("inode workset replacement of missing record"));
        }
        self.inode_changes
            .insert((view.to_owned(), inode.id), Some(inode));
        Ok(())
    }

    /// CREATE's typed insertions and replacements are validated before the
    /// request is accepted. No directory ranks are stored in the workset.
    pub(super) fn stage_file_creates(
        &mut self,
        view: &str,
        updates: BTreeMap<NsKey, NsValue>,
    ) -> Result<()> {
        if !self.tree.deferred() {
            return self.ns_insert_batch(view, updates);
        }
        if !self.view(view)?.writable {
            return Err(ArgosError::PermissionDenied(
                "immutable namespace view".into(),
            ));
        }
        for (key, value) in updates {
            match (key, value) {
                (NsKey::Inode(id), NsValue::Inode(inode)) if id == inode.id && inode.valid() => {
                    self.inode_changes
                        .insert((view.to_owned(), id), Some(*inode));
                }
                (NsKey::Entry(parent, name), NsValue::Entry(id))
                    if name_valid(&name) && id != 0 =>
                {
                    if self
                        .ns_get(view, &NsKey::Entry(parent, name.clone()))?
                        .is_some()
                    {
                        return Err(ArgosError::AlreadyExists("directory entry".into()));
                    }
                    self.entry_changes
                        .insert((view.to_owned(), parent, name), Some(id));
                }
                _ => return Err(corrupt("invalid typed file creation")),
            }
        }
        Ok(())
    }

    fn pending_dir_entries(&self, view: &str, parent: u64) -> BTreeMap<Vec<u8>, u64> {
        let start = (view.to_owned(), parent, Vec::new());
        let end = (view.to_owned(), parent, vec![255; 256]);
        let mut out = self
            .tree
            .pending_entries
            .range(start.clone()..end.clone())
            .map(|((_, _, name), id)| (name.clone(), *id))
            .collect::<BTreeMap<_, _>>();
        for ((_, _, name), id) in self.entry_changes.range(start..end) {
            if let Some(id) = id {
                out.insert(name.clone(), *id);
            } else {
                out.remove(name);
            }
        }
        out
    }

    /// Structural mutations retain their canonical implementation. First
    /// consume visible typed additions in this same edit, not a separate
    /// certified commit. All later operations see the new local root.
    fn materialize_creates(&mut self, view: &str) -> Result<()> {
        if self.tree.pending_entries.is_empty() && self.entry_changes.is_empty() {
            return Ok(());
        }
        let mut updates = BTreeMap::new();
        for ((v, parent, name), id) in &self.tree.pending_entries {
            if v == view
                && !self
                    .entry_changes
                    .contains_key(&(v.clone(), *parent, name.clone()))
            {
                updates.insert(NsKey::Entry(*parent, name.clone()), NsValue::Entry(*id));
            }
        }
        for ((v, parent, name), id) in &self.entry_changes {
            if v == view {
                if let Some(id) = id {
                    updates.insert(NsKey::Entry(*parent, name.clone()), NsValue::Entry(*id));
                }
            }
        }
        if updates.is_empty() {
            return Ok(());
        }
        for ((v, id), inode) in &self.tree.pending_inodes {
            if v == view && !self.inode_changes.contains_key(&(v.clone(), *id)) {
                updates.insert(NsKey::Inode(*id), NsValue::Inode(Box::new(inode.clone())));
            }
        }
        for ((v, id), inode) in &self.inode_changes {
            if v == view {
                if let Some(inode) = inode {
                    updates.insert(NsKey::Inode(*id), NsValue::Inode(Box::new(inode.clone())));
                }
            }
        }
        self.ns_materialize_batch(view, updates)
    }

    fn consume_inode_update(&mut self, view: &str, key: &NsKey) {
        match key {
            NsKey::Inode(id) => {
                let k = (view.to_owned(), *id);
                if self.inode_changes.contains_key(&k) || self.tree.pending_inodes.contains_key(&k)
                {
                    self.inode_changes.insert(k, None);
                }
            }
            NsKey::Entry(parent, name) => {
                let k = (view.to_owned(), *parent, name.clone());
                if self.entry_changes.contains_key(&k) || self.tree.pending_entries.contains_key(&k)
                {
                    self.entry_changes.insert(k, None);
                }
            }
            _ => {}
        }
    }

    pub(super) fn ns_insert_batch(
        &mut self,
        view: &str,
        updates: BTreeMap<NsKey, NsValue>,
    ) -> Result<()> {
        self.materialize_creates(view)?;
        self.ns_materialize_batch(view, updates)
    }

    pub(super) fn ns_materialize_batch(
        &mut self,
        view: &str,
        updates: BTreeMap<NsKey, NsValue>,
    ) -> Result<()> {
        if updates.is_empty() {
            return Ok(());
        }
        let mut record = self.view(view)?;
        if !record.writable {
            return Err(ArgosError::PermissionDenied(
                "immutable namespace view".into(),
            ));
        }
        let old = record
            .namespace
            .take()
            .ok_or_else(|| corrupt("missing namespace root"))?;
        for key in updates.keys() {
            self.consume_inode_update(view, key);
        }
        let updates = updates.into_iter().collect::<Vec<_>>();
        let (mut roots, consumed) = self.ns_batch_update(&old, &updates, true)?;
        while roots.len() > 1 {
            roots = roots
                .chunks(NS_FANOUT)
                .map(|part| self.ns_create(NsBody::Branch(part.to_vec())))
                .collect::<Result<Vec<_>>>()?;
        }
        let root = roots
            .pop()
            .ok_or_else(|| corrupt("empty batch namespace root"))?;
        self.ns_add_ref(&root)?;
        if !consumed {
            self.ns_retire(old)?;
        }
        record.namespace = Some(root);
        self.put_cached(view_key(view)?, record)
    }
    pub(super) fn ns_set(&mut self, view: &str, key: NsKey, value: Option<NsValue>) -> Result<()> {
        self.materialize_creates(view)?;
        self.consume_inode_update(view, &key);
        let mut view_record = self.view(view)?;
        if !view_record.writable {
            return Err(ArgosError::PermissionDenied(
                "immutable namespace view".into(),
            ));
        }
        let roots = match (&view_record.namespace, value) {
            (Some(root), value) => self.ns_update(root, key, value)?,
            (None, Some(value)) => self.ns_parts(NsBody::Leaf(vec![(key, value)]))?,
            (None, None) => return Ok(()),
        };
        let root = match roots.as_slice() {
            [] => None,
            [root] => Some(root.clone()),
            _ => Some(self.ns_create(NsBody::Branch(roots))?),
        };
        if root == view_record.namespace {
            return Ok(());
        }
        if let Some(root) = &root {
            self.ns_add_ref(root)?;
        }
        if let Some(old) = view_record.namespace.take() {
            self.ns_retire(old)?;
        }
        view_record.namespace = root;
        self.put_cached(view_key(view)?, view_record)
    }
    pub(super) fn ns_get(&self, view: &str, key: &NsKey) -> Result<Option<NsValue>> {
        if let NsKey::Inode(id) = key {
            let k = (view.to_owned(), *id);
            match self.inode_changes.get(&k) {
                Some(Some(inode)) => return Ok(Some(NsValue::Inode(Box::new(inode.clone())))),
                Some(None) => {}
                None => {
                    if let Some(inode) = self.tree.pending_inodes.get(&k) {
                        return Ok(Some(NsValue::Inode(Box::new(inode.clone()))));
                    }
                }
            }
        }
        if let NsKey::Entry(parent, name) = key {
            let k = (view.to_owned(), *parent, name.clone());
            match self.entry_changes.get(&k) {
                Some(Some(id)) => return Ok(Some(NsValue::Entry(*id))),
                Some(None) => {}
                None => {
                    if let Some(id) = self.tree.pending_entries.get(&k) {
                        return Ok(Some(NsValue::Entry(*id)));
                    }
                }
            }
        }
        let Some(root) = self.view(view)?.namespace else {
            return Ok(None);
        };
        let hints = self.read_hints();
        let revision = self.tree.visible_revision();
        let slot = ReadHints::slot(key);
        let mut next = Some(root.clone());
        if let Some(hints) = hints {
            let mut hints = hints.lock();
            hints.select(revision, &root);
            if let Some(leaf) = &hints.leaves[slot] {
                if leaf.min <= *key && *key <= leaf.max {
                    next = Some(leaf.clone());
                }
            }
        }
        while let Some(ptr) = next {
            let (node, refs) = self.ns_shared_node(&ptr)?;
            if refs == 0 {
                return Err(corrupt("unowned namespace node"));
            }
            match &node.body {
                NsBody::Leaf(entries) => {
                    if let Some(hints) = hints {
                        let mut hints = hints.lock();
                        hints.select(revision, &root);
                        hints.leaves[slot] = Some(ptr);
                    }
                    return Ok(entries
                        .binary_search_by(|(k, _)| k.cmp(key))
                        .ok()
                        .map(|i| entries[i].1.clone()));
                }
                NsBody::Branch(children) => {
                    let index = children.partition_point(|child| child.max < *key);
                    next = children
                        .get(index)
                        .filter(|child| child.min <= *key)
                        .cloned();
                }
            }
        }
        Ok(None)
    }
    /// Rank of the first key greater than or equal to the requested key.
    /// Child counts are authenticated in parent descriptors.
    fn ns_rank(&self, root: &NsRef, key: &NsKey) -> Result<u64> {
        if *key <= root.min {
            return Ok(0);
        }
        if *key > root.max {
            return Ok(root.records);
        }
        let (node, refs) = self.ns_shared_node(root)?;
        if refs == 0 {
            return Err(corrupt("unowned ranked namespace node"));
        }
        match &node.body {
            NsBody::Leaf(entries) => Ok(entries.partition_point(|(k, _)| k < key) as u64),
            NsBody::Branch(children) => {
                let mut count = 0u64;
                for child in children {
                    if child.max < *key {
                        count = count
                            .checked_add(child.records)
                            .ok_or_else(|| corrupt("namespace rank overflow"))?;
                    } else {
                        return count
                            .checked_add(self.ns_rank(child, key)?)
                            .ok_or_else(|| corrupt("namespace rank overflow"));
                    }
                }
                Ok(count)
            }
        }
    }
    fn ns_select(&self, root: &NsRef, mut index: u64) -> Result<Option<(NsKey, NsValue)>> {
        if index >= root.records {
            return Ok(None);
        }
        let (node, refs) = self.ns_shared_node(root)?;
        if refs == 0 {
            return Err(corrupt("unowned ranked namespace node"));
        }
        match &node.body {
            NsBody::Leaf(entries) => Ok(entries.get(index as usize).cloned()),
            NsBody::Branch(children) => {
                for child in children {
                    if index < child.records {
                        return self.ns_select(child, index);
                    }
                    index -= child.records;
                }
                Err(corrupt("namespace rank outside children"))
            }
        }
    }
    pub(super) fn ns_page_at(
        &self,
        view: &str,
        parent: u64,
        offset: u64,
        limit: usize,
    ) -> Result<DirectoryPage> {
        let root = self
            .view(view)?
            .namespace
            .ok_or_else(|| corrupt("missing namespace root"))?;
        let start = self.ns_rank(&root, &NsKey::Entry(parent, Vec::new()))?;
        let end = self.ns_rank(&root, &NsKey::Entry(parent, vec![255; 256]))?;
        if !(1..=1024).contains(&limit) {
            return Err(invalid("directory page budget must be 1..1024"));
        }
        let pending = self.pending_dir_entries(view, parent);
        let mut before = 0u64;
        for (name, id) in &pending {
            let rank = self
                .ns_rank(&root, &NsKey::Entry(parent, name.clone()))?
                .checked_sub(start)
                .and_then(|n| n.checked_add(before))
                .ok_or_else(|| corrupt("typed directory rank overflow"))?;
            if offset == rank {
                if limit == 1 {
                    return Ok((
                        vec![(name.clone(), *id)],
                        offset + 1 < end - start + pending.len() as u64,
                    ));
                }
                let (tail, more) = self.ns_page(view, parent, Some(name), limit - 1)?;
                let mut page = vec![(name.clone(), *id)];
                page.extend(tail);
                return Ok((page, more));
            }
            if offset < rank {
                break;
            }
            before += 1;
        }
        let Some(index) = start
            .checked_add(offset - before)
            .filter(|index| *index < end)
        else {
            return Ok((Vec::new(), false));
        };
        let (key, _) = self
            .ns_select(&root, index)?
            .ok_or_else(|| corrupt("directory rank missing"))?;
        let NsKey::Entry(dir, name) = key else {
            return Err(corrupt("directory rank type mismatch"));
        };
        if dir != parent {
            return Err(corrupt("directory rank parent mismatch"));
        }
        let value = match self.ns_get(view, &NsKey::Entry(dir, name.clone()))? {
            Some(NsValue::Entry(child)) => child,
            _ => return Err(corrupt("directory rank entry missing")),
        };
        if limit == 1 {
            return Ok((
                vec![(name, value)],
                offset + 1 < end - start + pending.len() as u64,
            ));
        }
        let (tail, more) = self.ns_page(view, parent, Some(&name), limit - 1)?;
        let mut page = vec![(name, value)];
        page.extend(tail);
        Ok((page, more))
    }

    /// Visit only the live inode key range, without collecting directory
    /// entries, historical namespace roots or the full inode records.
    pub(super) fn ns_visit_files(
        &self,
        view: &str,
        mut visit: impl FnMut(&NamespaceInode),
    ) -> Result<()> {
        let mut pending = self.view(view)?.namespace.into_iter().collect::<Vec<_>>();
        while let Some(ptr) = pending.pop() {
            if ptr.max < NsKey::Inode(0) || ptr.min > NsKey::Inode(u64::MAX) {
                continue;
            }
            let (node, _) = self.ns_shared_node(&ptr)?;
            match &node.body {
                NsBody::Branch(children) => pending.extend(children.iter().rev().cloned()),
                NsBody::Leaf(entries) => {
                    for (key, value) in entries {
                        if let (NsKey::Inode(_), NsValue::Inode(inode)) = (key, value) {
                            if inode.kind == NamespaceKind::File && inode.links != 0 {
                                visit(inode);
                            }
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// A bounded page of inode records, excluding directory-entry and
    /// snapshot trees. Count non-files too so a directory-heavy namespace
    /// cannot turn one background step into an unbounded traversal.
    pub(super) fn ns_inode_page(
        &self,
        view: &str,
        after: u64,
        limit: usize,
    ) -> Result<Vec<NamespaceInode>> {
        let lower = NsKey::Inode(after);
        let upper = NsKey::Inode(u64::MAX);
        let mut pending = self.view(view)?.namespace.into_iter().collect::<Vec<_>>();
        let mut result = Vec::new();
        while let Some(ptr) = pending.pop() {
            if ptr.max <= lower || ptr.min > upper {
                continue;
            }
            let node = self.ns_shared_body(&ptr)?;
            match &node.body {
                NsBody::Branch(children) => pending.extend(children.iter().rev().cloned()),
                NsBody::Leaf(entries) => {
                    for (key, value) in entries {
                        if key > &lower && key <= &upper {
                            if let NsValue::Inode(inode) = value {
                                result.push((**inode).clone());
                                if result.len() == limit {
                                    return Ok(result);
                                }
                            }
                        }
                    }
                }
            }
        }
        Ok(result)
    }

    pub(super) fn ns_orphans(&self, view: &str, limit: usize) -> Result<Vec<u64>> {
        if !(1..=128).contains(&limit) {
            return Err(invalid("orphan page budget must be 1..128"));
        }
        let mut pending = self.view(view)?.namespace.into_iter().collect::<Vec<_>>();
        let mut out = Vec::new();
        while let Some(ptr) = pending.pop() {
            if ptr.max < NsKey::Orphan(0) || ptr.min > NsKey::Orphan(u64::MAX) {
                continue;
            }
            let (node, refs) = self.ns_shared_node(&ptr)?;
            if refs == 0 {
                return Err(corrupt("unowned orphan index node"));
            }
            match &node.body {
                NsBody::Branch(children) => pending.extend(children.iter().rev().cloned()),
                NsBody::Leaf(entries) => {
                    for (key, value) in entries {
                        if let NsKey::Orphan(id) = key {
                            if *value != NsValue::Orphan {
                                return Err(corrupt("invalid orphan marker"));
                            }
                            out.push(*id);
                            if out.len() == limit {
                                return Ok(out);
                            }
                        }
                    }
                }
            }
        }
        Ok(out)
    }

    pub(super) fn ns_page(
        &self,
        view: &str,
        parent: u64,
        after: Option<&[u8]>,
        limit: usize,
    ) -> Result<DirectoryPage> {
        let (mut entries, base_more) = self.ns_base_page(view, parent, after, limit)?;
        let pending = self.pending_dir_entries(view, parent);
        if pending.is_empty() {
            return Ok((entries, base_more));
        }
        entries.extend(
            pending
                .into_iter()
                .filter(|(name, _)| after.is_none_or(|after| name.as_slice() > after)),
        );
        entries.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        if entries.windows(2).any(|w| w[0].0 == w[1].0) {
            return Err(corrupt("duplicate pending directory entry"));
        }
        let more = base_more || entries.len() > limit;
        entries.truncate(limit);
        Ok((entries, more))
    }

    fn ns_base_page(
        &self,
        view: &str,
        parent: u64,
        after: Option<&[u8]>,
        limit: usize,
    ) -> Result<DirectoryPage> {
        if !(1..=1024).contains(&limit) {
            return Err(invalid("directory page budget must be 1..1024"));
        }
        if after.is_some_and(|name| !name_valid(name)) {
            return Err(invalid("invalid directory cursor"));
        }
        let lower = NsKey::Entry(parent, after.unwrap_or_default().to_vec());
        let upper = NsKey::Entry(parent, vec![255; 256]);
        let mut pending = self.view(view)?.namespace.into_iter().collect::<Vec<_>>();
        let mut result = Vec::new();
        while let Some(ptr) = pending.pop() {
            if ptr.max <= lower || ptr.min >= upper {
                continue;
            }
            let (node, refs) = self.ns_shared_node(&ptr)?;
            if refs == 0 {
                return Err(corrupt("unowned namespace node"));
            }
            match &node.body {
                NsBody::Branch(children) => pending.extend(children.iter().rev().cloned()),
                NsBody::Leaf(entries) => {
                    for (key, value) in entries {
                        if key <= &lower || key >= &upper {
                            continue;
                        }
                        let (NsKey::Entry(_, name), NsValue::Entry(child)) = (key, value) else {
                            return Err(corrupt("directory range type mismatch"));
                        };
                        if result.len() == limit {
                            return Ok((result, true));
                        }
                        result.push((name.clone(), *child));
                    }
                }
            }
        }
        Ok((result, false))
    }
}

pub(super) fn audit_nodes(
    nodes: &BTreeMap<u64, NsNode>,
    roots: impl Iterator<Item = NsRef>,
) -> Result<()> {
    let mut pending = roots.collect::<Vec<_>>();
    let mut seen = BTreeSet::new();
    let mut counts = BTreeMap::<u64, u64>::new();
    while let Some(ptr) = pending.pop() {
        let count = counts.entry(ptr.id).or_default();
        *count = count
            .checked_add(1)
            .ok_or_else(|| corrupt("namespace audit count overflow"))?;
        let node = nodes
            .get(&ptr.id)
            .ok_or_else(|| corrupt("dangling namespace reference"))?;
        if node.body.descriptor(ptr.id)? != ptr {
            return Err(corrupt("namespace audit identity mismatch"));
        }
        if !seen.insert(ptr.id) {
            continue;
        }
        if let NsBody::Branch(children) = &node.body {
            pending.extend(children.iter().cloned());
        }
    }
    if nodes.len() != counts.len()
        || nodes
            .iter()
            .any(|(id, node)| counts.get(id) != Some(&node.refs) || node.refs == 0)
    {
        return Err(corrupt("namespace reference ledger mismatch"));
    }
    Ok(())
}

/// Exhaustive semantic audit of a published view. Intermediate retired
/// namespace roots need not describe a complete namespace transaction.
pub(super) fn audit_view(
    nodes: &BTreeMap<u64, NsNode>,
    root: &NsRef,
) -> Result<BTreeMap<u64, NamespaceInode>> {
    let mut inodes = BTreeMap::new();
    let mut entries = Vec::new();
    let mut orphans = BTreeSet::new();
    let mut quotas = BTreeMap::new();
    let mut pending = vec![root.clone()];
    let mut seen = BTreeSet::new();
    while let Some(ptr) = pending.pop() {
        if !seen.insert(ptr.id) {
            return Err(corrupt("duplicate namespace node within view"));
        }
        let node = nodes
            .get(&ptr.id)
            .ok_or_else(|| corrupt("missing namespace audit node"))?;
        match &node.body {
            NsBody::Branch(children) => pending.extend(children.iter().cloned()),
            NsBody::Leaf(records) => {
                for (key, value) in records {
                    match (key, value) {
                        (NsKey::Inode(id), NsValue::Inode(inode)) => {
                            if inodes.insert(*id, (**inode).clone()).is_some() {
                                return Err(corrupt("duplicate namespace inode"));
                            }
                        }
                        (NsKey::Entry(parent, _), NsValue::Entry(child)) => {
                            entries.push((*parent, *child))
                        }
                        (NsKey::Orphan(id), NsValue::Orphan) => {
                            if !orphans.insert(*id) {
                                return Err(corrupt("duplicate orphan marker"));
                            }
                        }
                        (NsKey::QuotaMember(file, root), NsValue::QuotaMember(count)) => {
                            if quotas.insert((*file, *root), *count).is_some() {
                                return Err(corrupt("duplicate quota membership"));
                            }
                        }
                        _ => return Err(corrupt("invalid namespace audit record")),
                    }
                }
            }
        }
    }
    if !inodes.get(&1).is_some_and(|root| {
        root.kind == NamespaceKind::Directory && root.parent == 1 && root.links == 1
    }) {
        return Err(corrupt("missing valid namespace root inode"));
    }
    let mut links = BTreeMap::<u64, u64>::new();
    let mut subdirs = BTreeMap::<u64, u64>::new();
    let mut children = BTreeMap::<u64, Vec<u64>>::new();
    for (parent, child) in entries {
        if !inodes
            .get(&parent)
            .is_some_and(|node| node.kind == NamespaceKind::Directory && node.links != 0)
        {
            return Err(corrupt(
                "directory entry has missing or non-directory parent",
            ));
        }
        let inode = inodes
            .get(&child)
            .ok_or_else(|| corrupt("directory entry references missing inode"))?;
        if inode.links == 0
            || child == 1
            || (inode.kind == NamespaceKind::Directory && inode.parent != parent)
        {
            return Err(corrupt("invalid directory parent edge"));
        }
        if inode.kind == NamespaceKind::Directory {
            *subdirs.entry(parent).or_default() += 1;
        }
        let count = links.entry(child).or_default();
        *count = count
            .checked_add(1)
            .ok_or_else(|| corrupt("namespace link overflow"))?;
        children.entry(parent).or_default().push(child);
    }
    for (&id, inode) in &inodes {
        if inode.subdirs != subdirs.get(&id).copied().unwrap_or(0) {
            return Err(corrupt("directory subdirectory ledger mismatch"));
        }
        if orphans.contains(&id) != (inode.links == 0) {
            return Err(corrupt("orphan ownership mismatch"));
        }
        if id != 1
            && inode.links != 0
            && (links.get(&id) != Some(&inode.links)
                || inode.kind == NamespaceKind::Directory && inode.links != 1)
        {
            return Err(corrupt("namespace link ledger mismatch"));
        }
    }
    let mut reachable = BTreeSet::new();
    let mut pending = vec![1];
    while let Some(id) = pending.pop() {
        if !reachable.insert(id) {
            if inodes[&id].kind == NamespaceKind::Directory {
                return Err(corrupt("namespace directory cycle"));
            }
            continue;
        }
        if let Some(children) = children.get(&id) {
            pending.extend(children);
        }
    }
    for id in orphans {
        if !inodes.contains_key(&id) || !reachable.insert(id) {
            return Err(corrupt("invalid orphan reachability"));
        }
    }
    if reachable.len() != inodes.len() {
        return Err(corrupt("unreachable namespace inode"));
    }
    quota::audit(&inodes, &children, &quotas)?;
    Ok(inodes)
}

pub(super) fn inode(tx: &Edit<'_>, view: &str, id: u64) -> Result<NamespaceInode> {
    match tx.ns_get(view, &NsKey::Inode(id))? {
        Some(NsValue::Inode(inode)) => Ok(*inode),
        None => Err(ArgosError::NotFound(format!("inode {id}"))),
        _ => Err(corrupt("namespace inode type mismatch")),
    }
}
pub(super) fn child(tx: &Edit<'_>, view: &str, parent: u64, name: &[u8]) -> Result<Option<u64>> {
    validate_name(name)?;
    if inode(tx, view, parent)?.kind != NamespaceKind::Directory {
        return Err(ArgosError::NotDirectory(format!("inode {parent}")));
    }
    match tx.ns_get(view, &NsKey::Entry(parent, name.to_vec()))? {
        Some(NsValue::Entry(id)) => Ok(Some(id)),
        None => Ok(None),
        _ => Err(corrupt("namespace dirent type mismatch")),
    }
}
pub(super) fn set_inode(tx: &mut Edit<'_>, view: &str, inode: NamespaceInode) -> Result<()> {
    tx.ns_insert_batch(
        view,
        BTreeMap::from([(NsKey::Inode(inode.id), NsValue::Inode(Box::new(inode)))]),
    )
}
pub(super) fn set_child(
    tx: &mut Edit<'_>,
    view: &str,
    parent: u64,
    name: &[u8],
    id: Option<u64>,
) -> Result<()> {
    tx.ns_set(
        view,
        NsKey::Entry(parent, name.to_vec()),
        id.map(NsValue::Entry),
    )
}

#[cfg(test)]
mod private_cow_tests {
    use super::*;
    use crate::storage::raw::paged_metadata::Arena;
    #[test]
    fn typed_inode_updates_do_not_construct_namespace_nodes_until_certification() {
        let dir = tempfile::tempdir().unwrap();
        let image = dir.path().join("typed-inode-workset.img");
        std::fs::File::create(&image)
            .unwrap()
            .set_len(16 * 1024 * 1024)
            .unwrap();
        let backend = std::sync::Arc::new(
            crate::backend::FileBlockBackend::open_loop(&[image], true).unwrap(),
        );
        let tree = TypedMetadata::format(
            backend,
            [20; 16],
            vec![Arena {
                disk_id: "disk-0000".into(),
                offset: 0,
                length: 16 * 1024 * 1024,
            }],
        )
        .unwrap();
        let mut graph =
            ObjectGraph::initialize_with(tree, false, TypedChanges::new(), Some(65536)).unwrap();
        let mut edit = Edit::new(&graph.tree).unwrap();
        let mut file = inode(&edit, "live", 1).unwrap();
        file.id = edit.id().unwrap();
        file.kind = NamespaceKind::File;
        file.mode = 0o600;
        file.links = 1;
        file.subdirs = 0;
        let id = file.id;
        set_inode(&mut edit, "live", file).unwrap();
        set_child(&mut edit, "live", 1, b"typed", Some(id)).unwrap();
        let changes = edit.finish().unwrap();
        graph.tree.commit(&changes).unwrap();
        graph.tree.set_deferred(true).unwrap();
        let edit = Edit::new(&graph.tree).unwrap();
        let old_root = edit.view("live").unwrap().namespace.unwrap();
        let cursor = edit.state.next_id;
        let txid = graph.tree.txid();
        drop(edit);
        for time in 1..10 {
            let mut edit = Edit::new(&graph.tree).unwrap();
            let mut file = inode(&edit, "live", id).unwrap();
            file.mtime_ns = time;
            edit.stage_file_inode("live", file).unwrap();
            assert_eq!(edit.state.next_id, cursor);
            assert_eq!(edit.view("live").unwrap().namespace.unwrap(), old_root);
            let changes = edit.finish_foreground().unwrap();
            assert!(changes.changes.is_empty());
            graph.tree.commit_foreground_edit(changes).unwrap();
            assert_eq!(graph.tree.pending_inodes.len(), 1);
            assert_eq!(graph.tree.txid(), txid);
            assert_eq!(
                inode(&Edit::new(&graph.tree).unwrap(), "live", id)
                    .unwrap()
                    .mtime_ns,
                time
            );
        }
        graph.tree.flush_pending().unwrap();
        assert!(graph.tree.pending_inodes.is_empty());
        assert_eq!(graph.tree.pending_inode_bytes, 0);
        assert_eq!(graph.tree.txid(), txid + 1);
        let edit = Edit::new(&graph.tree).unwrap();
        assert_ne!(edit.view("live").unwrap().namespace.unwrap(), old_root);
        assert_eq!(inode(&edit, "live", id).unwrap().mtime_ns, 9);
        assert_eq!(edit.state.next_id, cursor + 2); // new leaf and certified retirement record
        drop(edit);
        graph.audit().unwrap();
    }

    #[test]
    fn exclusive_unpublished_namespace_id_is_reused_but_certified_id_is_not() {
        let dir = tempfile::tempdir().unwrap();
        let image = dir.path().join("namespace-reuse.img");
        std::fs::File::create(&image)
            .unwrap()
            .set_len(16 * 1024 * 1024)
            .unwrap();
        let backend = std::sync::Arc::new(
            crate::backend::FileBlockBackend::open_loop(&[image], true).unwrap(),
        );
        let tree = TypedMetadata::format(
            backend,
            [19; 16],
            vec![Arena {
                disk_id: "disk-0000".into(),
                offset: 0,
                length: 16 * 1024 * 1024,
            }],
        )
        .unwrap();
        let mut graph =
            ObjectGraph::initialize_with(tree, false, TypedChanges::new(), Some(65536)).unwrap();
        graph.tree.set_deferred(true).unwrap();
        let certified = Edit::new(&graph.tree)
            .unwrap()
            .view("live")
            .unwrap()
            .namespace
            .unwrap();
        let txid = graph.tree.txid();
        let mut first = None;
        for time in 1..9 {
            let mut edit = Edit::new(&graph.tree).unwrap();
            let mut root = inode(&edit, "live", 1).unwrap();
            root.mtime_ns = time;
            set_inode(&mut edit, "live", root).unwrap();
            let next = edit.view("live").unwrap().namespace.unwrap();
            assert_ne!(next.id, certified.id);
            if let Some((id, cursor)) = first {
                assert_eq!(next.id, id);
                assert_eq!(edit.state.next_id, cursor);
            } else {
                first = Some((next.id, edit.state.next_id));
            }
            assert_eq!(inode(&edit, "live", 1).unwrap().mtime_ns, time);
            let changes = edit.finish_foreground().unwrap();
            graph.tree.commit_foreground_edit(changes).unwrap();
            assert_eq!(graph.tree.txid(), txid);
        }
        graph.tree.flush_pending().unwrap();
        assert_eq!(graph.tree.txid(), txid + 1);
        let mut edit = Edit::new(&graph.tree).unwrap();
        let mut root = inode(&edit, "live", 1).unwrap();
        root.mtime_ns = 99;
        set_inode(&mut edit, "live", root).unwrap();
        assert_ne!(
            edit.view("live").unwrap().namespace.unwrap().id,
            first.unwrap().0
        );
        // The last edit was never committed; the published attribute remains.
        drop(edit);
        assert_eq!(
            inode(&Edit::new(&graph.tree).unwrap(), "live", 1)
                .unwrap()
                .mtime_ns,
            8
        );
    }
}
