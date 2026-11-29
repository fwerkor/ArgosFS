//! Experimental namespace-owning managed filesystem. Explicit view handles
//! (also used by the experimental read-only FUSE frontend); point/range reads do not materialize the
//! namespace. Fixed block size and bounded compound operations are part of
//! this prototype, not a final POSIX contract.
use super::*;
use crate::storage::raw::paged_metadata::objects::namespace::{
    self as ns, DirectoryPage, NamespaceInode, NamespaceKind, NsKey,
};

pub const BLOCK_SIZE: u64 = 64 * 1024;
const MAX_DEPTH: usize = 1024;

pub struct ManagedFilesystem {
    inner: ManagedObjectGraph,
}

impl ManagedFilesystem {
    pub fn initialize(tree: TypedMetadata, regions: Vec<DataRegion>) -> Result<Self> {
        Ok(Self {
            inner: ManagedObjectGraph::initialize_inner(tree, regions, true)?,
        })
    }
    pub fn open(tree: TypedMetadata) -> Result<Self> {
        let inner = ManagedObjectGraph::open_inner(tree)?;
        let tx = edit::Edit::new(&inner.graph.tree)?;
        let root = ns::inode(&tx, "live", 1)?;
        if root.kind != NamespaceKind::Directory || root.parent != 1 {
            return Err(corrupt("invalid root directory"));
        }
        Ok(Self { inner })
    }
    fn edit(&self) -> Result<edit::Edit<'_>> {
        edit::Edit::new(&self.inner.graph.tree)
    }
    pub fn txid(&self) -> u64 {
        self.inner.txid()
    }
    pub fn stat(&self, view: &str, ino: u64) -> Result<NamespaceInode> {
        ns::inode(&self.edit()?, view, ino)
    }
    pub fn lookup(&self, view: &str, parent: u64, name: &[u8]) -> Result<Option<u64>> {
        ns::child(&self.edit()?, view, parent, name)
    }
    pub fn readdir(
        &self,
        view: &str,
        parent: u64,
        after: Option<&[u8]>,
        limit: usize,
    ) -> Result<DirectoryPage> {
        let tx = self.edit()?;
        if ns::inode(&tx, view, parent)?.kind != NamespaceKind::Directory {
            return Err(ArgosError::NotDirectory(parent.to_string()));
        }
        tx.ns_page(view, parent, after, limit)
    }
    /// Stable ordinal pagination on an immutable view (FUSE directory
    /// offsets), without a full directory cache or prefix scan.
    pub fn readdir_at(
        &self,
        view: &str,
        parent: u64,
        offset: u64,
        limit: usize,
    ) -> Result<DirectoryPage> {
        let tx = self.edit()?;
        if ns::inode(&tx, view, parent)?.kind != NamespaceKind::Directory {
            return Err(ArgosError::NotDirectory(parent.to_string()));
        }
        tx.ns_page_at(view, parent, offset, limit)
    }

    #[allow(clippy::too_many_arguments)] // POSIX creation parameters
    pub fn create(
        &mut self,
        view: &str,
        parent: u64,
        name: &[u8],
        kind: NamespaceKind,
        mode: u32,
        uid: u32,
        gid: u32,
    ) -> Result<u64> {
        let mut tx = self.edit()?;
        if ns::child(&tx, view, parent, name)?.is_some() {
            return Err(ArgosError::AlreadyExists("directory entry".into()));
        }
        let id = tx.id()?;
        ns::set_inode(
            &mut tx,
            view,
            NamespaceInode {
                id,
                kind,
                mode,
                uid,
                gid,
                size: 0,
                links: 1,
                parent,
            },
        )?;
        ns::set_child(&mut tx, view, parent, name, Some(id))?;
        let changes = tx.finish()?;
        self.inner.graph.tree.commit(&changes)?;
        Ok(id)
    }
    pub fn link(&mut self, view: &str, ino: u64, parent: u64, name: &[u8]) -> Result<()> {
        let mut tx = self.edit()?;
        let mut node = ns::inode(&tx, view, ino)?;
        if node.kind != NamespaceKind::File {
            return Err(invalid("directory hard links are forbidden"));
        }
        if ns::child(&tx, view, parent, name)?.is_some() {
            return Err(ArgosError::AlreadyExists("directory entry".into()));
        }
        node.links = node
            .links
            .checked_add(1)
            .ok_or_else(|| invalid("inode link count overflow"))?;
        ns::set_inode(&mut tx, view, node)?;
        ns::set_child(&mut tx, view, parent, name, Some(ino))?;
        let changes = tx.finish()?;
        self.inner.graph.tree.commit(&changes)?;
        Ok(())
    }
    fn remove_link(
        tx: &mut edit::Edit<'_>,
        view: &str,
        parent: u64,
        name: &[u8],
        id: u64,
    ) -> Result<()> {
        let mut node = ns::inode(tx, view, id)?;
        if node.kind == NamespaceKind::Directory && !tx.ns_page(view, id, None, 1)?.0.is_empty() {
            return Err(ArgosError::DirectoryNotEmpty(id.to_string()));
        }
        ns::set_child(tx, view, parent, name, None)?;
        node.links = node
            .links
            .checked_sub(1)
            .ok_or_else(|| corrupt("link count underflow"))?;
        if node.links != 0 {
            ns::set_inode(tx, view, node)?;
        } else {
            tx.remove_inode_blocks(view, id, 0)?;
            tx.ns_set(view, NsKey::Inode(id), None)?;
        }
        Ok(())
    }
    pub fn unlink(&mut self, view: &str, parent: u64, name: &[u8]) -> Result<()> {
        let mut tx = self.edit()?;
        let id = ns::child(&tx, view, parent, name)?
            .ok_or_else(|| ArgosError::NotFound("directory entry".into()))?;
        Self::remove_link(&mut tx, view, parent, name, id)?;
        let changes = tx.finish()?;
        self.inner.graph.tree.commit(&changes)?;
        Ok(())
    }
    pub fn rename(&mut self, view: &str, from: u64, old: &[u8], to: u64, new: &[u8]) -> Result<()> {
        let mut tx = self.edit()?;
        let id = ns::child(&tx, view, from, old)?
            .ok_or_else(|| ArgosError::NotFound("rename source".into()))?;
        let target = ns::child(&tx, view, to, new)?;
        if target == Some(id) {
            return Ok(());
        }
        let mut node = ns::inode(&tx, view, id)?;
        if node.kind == NamespaceKind::Directory {
            let mut ancestor = to;
            for depth in 0..MAX_DEPTH {
                if ancestor == id {
                    return Err(invalid("directory rename would create a cycle"));
                }
                if ancestor == 1 {
                    break;
                }
                if depth + 1 == MAX_DEPTH {
                    return Err(invalid("directory ancestry exceeds limit"));
                }
                ancestor = ns::inode(&tx, view, ancestor)?.parent;
            }
        }
        if let Some(target) = target {
            if ns::inode(&tx, view, target)?.kind != node.kind {
                return Err(invalid("rename type mismatch"));
            }
            Self::remove_link(&mut tx, view, to, new, target)?;
        }
        ns::set_child(&mut tx, view, from, old, None)?;
        ns::set_child(&mut tx, view, to, new, Some(id))?;
        if node.kind == NamespaceKind::Directory {
            node.parent = to;
            ns::set_inode(&mut tx, view, node)?;
        }
        let changes = tx.finish()?;
        self.inner.graph.tree.commit(&changes)?;
        Ok(())
    }
    /// One aligned logical block per transaction. Short writes preserve
    /// the previous block tail; holes read as zero. Caller handles splitting
    /// arbitrary write requests into bounded blocks.
    pub fn write_at(
        &mut self,
        view: &str,
        ino: u64,
        offset: u64,
        data: &[u8],
        layout: &ObjectLayout,
    ) -> Result<usize> {
        let mut node = self.stat(view, ino)?;
        if node.kind != NamespaceKind::File {
            return Err(ArgosError::IsDirectory(ino.to_string()));
        }
        if data.is_empty() {
            return Ok(0);
        }
        let start = offset / BLOCK_SIZE * BLOCK_SIZE;
        let within = (offset - start) as usize;
        let end = within
            .checked_add(data.len())
            .filter(|end| *end <= BLOCK_SIZE as usize)
            .ok_or_else(|| invalid("write crosses object boundary"))?;
        let logical_end = offset
            .checked_add(data.len() as u64)
            .ok_or_else(|| invalid("file offset overflow"))?;
        let key = BlockKey {
            inode: ino,
            offset: start,
        };
        let mut bytes = self.inner.read_plain(view, key)?.unwrap_or_default();
        bytes.resize(bytes.len().max(end), 0);
        bytes[within..end].copy_from_slice(data);
        let (encoding, payloads) = codec::encode(&bytes, layout)?;
        node.size = node.size.max(logical_end);
        self.inner
            .write_with_edit(view, key, encoding, &payloads, codec::decode_full, |tx| {
                ns::set_inode(tx, view, node)
            })?;
        Ok(data.len())
    }
    /// Shrink removes whole covered Block subtrees without enumerating
    /// their mappings. A partial last block is rewritten in the same
    /// transaction as the inode and range removal, so regrowth cannot
    /// expose truncated historical bytes.
    pub fn truncate(
        &mut self,
        view: &str,
        ino: u64,
        size: u64,
        layout: &ObjectLayout,
    ) -> Result<()> {
        let mut inode = self.stat(view, ino)?;
        if inode.kind != NamespaceKind::File {
            return Err(ArgosError::IsDirectory(ino.to_string()));
        }
        if size == inode.size {
            return Ok(());
        }
        let shrink = size < inode.size;
        inode.size = size;
        let start = size / BLOCK_SIZE * BLOCK_SIZE;
        let within = (size - start) as usize;
        let remove_from = if within == 0 {
            Some(start)
        } else {
            start.checked_add(BLOCK_SIZE)
        };
        if shrink && within != 0 {
            let key = BlockKey {
                inode: ino,
                offset: start,
            };
            if let Some(mut bytes) = self.inner.read_plain(view, key)? {
                if bytes.len() > within {
                    bytes.truncate(within);
                    let (encoding, payloads) = codec::encode(&bytes, layout)?;
                    self.inner.write_with_edit(
                        view,
                        key,
                        encoding,
                        &payloads,
                        codec::decode_full,
                        |tx| {
                            if let Some(offset) = remove_from {
                                tx.remove_inode_blocks(view, ino, offset)?;
                            }
                            ns::set_inode(tx, view, inode)
                        },
                    )?;
                    return Ok(());
                }
            }
        }
        let mut tx = self.edit()?;
        if shrink {
            if let Some(offset) = remove_from {
                tx.remove_inode_blocks(view, ino, offset)?;
            }
        }
        ns::set_inode(&mut tx, view, inode)?;
        let changes = tx.finish()?;
        self.inner.graph.tree.commit(&changes)?;
        Ok(())
    }

    pub fn read_at(&self, view: &str, ino: u64, offset: u64, length: usize) -> Result<Vec<u8>> {
        let node = self.stat(view, ino)?;
        if node.kind != NamespaceKind::File {
            return Err(ArgosError::IsDirectory(ino.to_string()));
        }
        if length > MAX_PAYLOAD {
            return Err(invalid("read budget exceeded"));
        }
        let count = (node.size.saturating_sub(offset)).min(length as u64) as usize;
        let mut output = vec![0; count];
        let mut done = 0;
        while done < count {
            let current = offset + done as u64;
            let start = current / BLOCK_SIZE * BLOCK_SIZE;
            let within = (current - start) as usize;
            let amount = (BLOCK_SIZE as usize - within).min(count - done);
            if let Some(block) = self.inner.read_plain(
                view,
                BlockKey {
                    inode: ino,
                    offset: start,
                },
            )? {
                if within < block.len() {
                    let available = amount.min(block.len() - within);
                    output[done..done + available]
                        .copy_from_slice(&block[within..within + available]);
                }
            }
            done += amount;
        }
        Ok(output)
    }
    /// Whole view operation, both roots published in one certified commit.
    pub fn fork_view(&mut self, source: &str, name: &str, writable: bool) -> Result<u64> {
        self.inner.fork_view(source, name, writable)
    }
    pub fn delete_view(&mut self, name: &str) -> Result<()> {
        self.inner.delete_view(name)
    }
    pub fn rollback(&mut self, destination: &str, source: &str) -> Result<()> {
        let mut tx = self.edit()?;
        let source = tx.view(source)?;
        let mut dest = tx.view(destination)?;
        if !dest.writable {
            return Err(ArgosError::PermissionDenied(
                "immutable namespace view".into(),
            ));
        }
        if source.namespace.is_none() {
            return Err(corrupt("source has no namespace root"));
        }
        if source.root == dest.root && source.namespace == dest.namespace {
            return Ok(());
        }
        if let Some(root) = source.root {
            tx.add_node_ref(root)?;
        }
        if let Some(root) = dest.root {
            tx.retire_node(root)?;
        }
        if let Some(root) = &source.namespace {
            tx.ns_add_ref(root)?;
        }
        if let Some(root) = dest.namespace.take() {
            tx.ns_retire(root)?;
        }
        dest.root = source.root;
        dest.namespace = source.namespace;
        tx.put(view_key(destination)?, &dest)?;
        let changes = tx.finish()?;
        self.inner.graph.tree.commit(&changes)?;
        Ok(())
    }
    pub fn rotate(&mut self) -> Result<()> {
        self.inner.rotate()
    }
    pub fn collect_nodes(&mut self, budget: usize) -> Result<usize> {
        self.inner.collect_nodes(budget)
    }
    pub fn collect_placements(&mut self, budget: usize) -> Result<usize> {
        self.inner.collect_placements(budget)
    }
    pub fn audit(&self) -> Result<audit::AuditReport> {
        self.inner.audit()
    }
}
