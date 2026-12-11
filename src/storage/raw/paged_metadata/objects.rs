//! Canonical logical block DAG and pool-wide object ownership.
//!
//! The certified namespace, stable object records, and physical placement
//! ledger are shared by all production storage backends.
use super::typed::{
    canonical_binary, decode_record, encode_binary_payload, encode_binary_record, encode_record,
};
use super::{ScanOrder, ScanWindow, TypedChanges, TypedKey, TypedMetadata};
use crate::error::{ArgosError, Result};
use crate::types::{FileBlock, PhysicalExtent, ShardLocation};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    ops::Bound,
};

mod audit;
mod digest;
mod edit;
use digest::ContentDigest;
mod file_block_wire;
mod namespace;
pub use namespace::{DirectoryPage, NamespaceInode, NamespaceKind};
mod managed;
pub(in crate::storage::raw::paged_metadata) use managed::block_tree_reclaim_reserve;
pub use managed::{
    ConversionReport, DataRegion, DataUsage, EvacuationProgress, FileCreate, InodeUpdate,
    ManagedFilesystem, ManagedObjectGraph, ObjectLayout, ReplacementReport, ScrubFailure,
    ScrubPage, ScrubProgress, WriteVerification,
};
pub(crate) use managed::{MemberObservation, OnlineDedup, OnlineTier};

const VIEW: u16 = 17;
const OBJECT: u16 = 18;
const OBJECT_REF: u16 = 19;
const NODE: u16 = 20;
const RETIRE: u16 = 21;
const NODE_REF: u16 = 22;
const LIFECYCLE: u16 = 23;
const PLACEMENT: u16 = 12;
const FANOUT: usize = 32;
const GC_NAMESPACE_DESCENDANTS_PER_EDGE: usize = 32;
const MAX_LEVEL: u8 = 16;
const SCAN_BYTES: usize = super::wire::MAX_VALUE + 4096;

fn corrupt(message: &str) -> ArgosError {
    ArgosError::CorruptedMetadata(message.into())
}
fn invalid(message: &str) -> ArgosError {
    ArgosError::Invalid(message.into())
}
fn key(domain: u16, suffix: &[u8]) -> TypedKey {
    TypedKey::new(domain, suffix).expect("bounded internal key")
}
fn id_key(domain: u16, id: u64) -> TypedKey {
    key(domain, &id.to_be_bytes())
}
fn encode_edit_record(key: &TypedKey, value: &impl Serialize) -> Result<Vec<u8>> {
    if matches!(
        key.domain(),
        VIEW | OBJECT
            | NODE
            | NODE_REF
            | OBJECT_REF
            | PLACEMENT
            | RETIRE
            | managed::REGION
            | managed::FREE
    ) || *key == lifecycle_key()
    {
        encode_binary_record(value)
    } else {
        encode_record(value)
    }
}
fn lifecycle_key() -> TypedKey {
    key(LIFECYCLE, b"object-graph/v3")
}
fn view_key(name: &str) -> Result<TypedKey> {
    if name.is_empty()
        || name.len() > 255
        || name == "."
        || name == ".."
        || name.contains(['/', '\0'])
    {
        return Err(invalid("invalid logical view name"));
    }
    Ok(key(VIEW, name.as_bytes()))
}
fn retirement_key(tag: u8, id: u64) -> TypedKey {
    let mut suffix = [0; 9];
    suffix[0] = tag;
    suffix[1..].copy_from_slice(&id.to_be_bytes());
    key(RETIRE, &suffix)
}
fn placement_prefix(disk: &str) -> Result<TypedKey> {
    if disk.is_empty() || disk.len() > 512 {
        return Err(invalid("invalid object placement disk ID"));
    }
    let mut suffix = (disk.len() as u16).to_be_bytes().to_vec();
    suffix.extend_from_slice(disk.as_bytes());
    Ok(key(PLACEMENT, &suffix))
}
fn placement_key(extent: &PhysicalExtent) -> Result<TypedKey> {
    let mut bytes = placement_prefix(&extent.disk_id)?.as_bytes().to_vec();
    bytes.extend_from_slice(&extent.offset.to_be_bytes());
    TypedKey::from_bytes(bytes)
}
fn prefix_window(prefix: TypedKey, limit: usize) -> ScanWindow<TypedKey> {
    ScanWindow {
        start: Bound::Included(prefix.clone()),
        end: prefix
            .prefix_end()
            .map_or(Bound::Unbounded, Bound::Excluded),
        max_records: limit,
        max_bytes: SCAN_BYTES,
        order: ScanOrder::Ascending,
    }
}
fn read<T: DeserializeOwned>(tree: &TypedMetadata, key: TypedKey) -> Result<Option<T>> {
    tree.get(key)?.as_deref().map(decode_record).transpose()
}
fn required<T: DeserializeOwned>(tree: &TypedMetadata, key: TypedKey) -> Result<T> {
    read(tree, key)?.ok_or_else(|| corrupt("missing logical ownership record"))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
pub struct BlockKey {
    pub inode: u64,
    pub offset: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Mapping {
    pub object: u64,
    pub length: u64,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Placement {
    pub revision: u64,
    /// Transaction that published this encoding. Records exactly when the
    /// bytes became durable, which is what an audit needs to tell a
    /// pre-encryption placement from an illegal new plaintext one.
    #[serde(default)]
    pub written_txid: u64,
    /// Existing stripe encoding, normalized to raw_offset=0. Placement is
    /// independent of a view/mapping; encryption identity is not rewritten.
    #[serde(with = "file_block_wire")]
    pub encoding: FileBlock,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Object {
    pub id: u64,
    pub length: u64,
    pub digest: String,
    pub placement: Placement,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
struct NodeRef {
    id: u64,
    digest: [u8; 32],
    min: BlockKey,
    max: BlockKey,
    last_end: u64,
    mapped_bytes: u128,
    mapped_sectors: u128,
    level: u8,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
enum NodeBody {
    Leaf(Vec<(BlockKey, Mapping)>),
    Branch(Vec<NodeRef>),
}

impl NodeBody {
    fn descriptor(&self, id: u64) -> Result<NodeRef> {
        self.descriptor_from_canonical(id, &canonical_binary(self)?)
    }

    fn descriptor_from_canonical(&self, id: u64, bytes: &[u8]) -> Result<NodeRef> {
        let (min, max, last_end, level) = match self {
            Self::Leaf(items) => {
                if items.is_empty()
                    || items.len() > FANOUT
                    || items.iter().any(|(key, m)| {
                        key.inode == 0
                            || m.object == 0
                            || m.length == 0
                            || key.offset.checked_add(m.length).is_none()
                    })
                    || items.windows(2).any(|pair| {
                        pair[0].0 >= pair[1].0
                            || (pair[0].0.inode == pair[1].0.inode
                                && pair[0].0.offset.saturating_add(pair[0].1.length)
                                    > pair[1].0.offset)
                    })
                {
                    return Err(corrupt("invalid logical block leaf"));
                }
                (
                    items[0].0,
                    items.last().unwrap().0,
                    items.last().unwrap().0.offset + items.last().unwrap().1.length,
                    0,
                )
            }
            Self::Branch(children) => {
                if children.is_empty()
                    || children.len() > FANOUT
                    || children.iter().any(|c| {
                        c.id == 0
                            || c.min > c.max
                            || c.last_end <= c.max.offset
                            || c.level != children[0].level
                    })
                    || children.windows(2).any(|pair| {
                        pair[0].max >= pair[1].min
                            || (pair[0].max.inode == pair[1].min.inode
                                && pair[0].last_end > pair[1].min.offset)
                    })
                {
                    return Err(corrupt("invalid logical block branch"));
                }
                (
                    children[0].min,
                    children.last().unwrap().max,
                    children.last().unwrap().last_end,
                    children[0]
                        .level
                        .checked_add(1)
                        .filter(|l| *l <= MAX_LEVEL)
                        .ok_or_else(|| corrupt("logical block height exceeds limit"))?,
                )
            }
        };
        let (mapped_bytes, mapped_sectors) = match self {
            Self::Leaf(items) => {
                items
                    .iter()
                    .try_fold((0u128, 0u128), |(bytes, sectors), (_, m)| -> Result<_> {
                        Ok((
                            bytes
                                .checked_add(m.length as u128)
                                .ok_or_else(|| corrupt("mapped byte count overflow"))?,
                            sectors
                                .checked_add(m.length.div_ceil(512) as u128)
                                .ok_or_else(|| corrupt("mapped sector count overflow"))?,
                        ))
                    })?
            }
            Self::Branch(children) => children.iter().try_fold(
                (0u128, 0u128),
                |(bytes, sectors), child| -> Result<_> {
                    Ok((
                        bytes
                            .checked_add(child.mapped_bytes)
                            .ok_or_else(|| corrupt("mapped byte count overflow"))?,
                        sectors
                            .checked_add(child.mapped_sectors)
                            .ok_or_else(|| corrupt("mapped sector count overflow"))?,
                    ))
                },
            )?,
        };
        let digest = crate::util::digest_parts(&[
            b"ArgosFS/BlockNode/binary-v1\0",
            &id.to_be_bytes(),
            bytes,
        ]);
        Ok(NodeRef {
            id,
            digest,
            min,
            max,
            last_end,
            mapped_bytes,
            mapped_sectors,
            level,
        })
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
struct Node {
    body: NodeBody,
    #[serde(skip)]
    refs: u64,
}

/// Independently authenticated small ownership record. The immutable node
/// body is not rewritten merely to add or remove an incoming edge.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct NodeLedger<P> {
    pointer: P,
    refs: u64,
}

fn cached_block_body(tree: &TypedMetadata, id: u64) -> Result<(NodeRef, Node)> {
    tree.cached_verified(id_key(NODE, id), |bytes| {
        let node: Node = decode_record(bytes)?;
        Ok((node.body.descriptor(id)?, node))
    })
}
fn verified_node(tree: &TypedMetadata, ptr: NodeRef) -> Result<Node> {
    let (actual, mut node) = cached_block_body(tree, ptr.id)?;
    let ledger: NodeLedger<NodeRef> =
        tree.cached_verified(id_key(NODE_REF, ptr.id), decode_record)?;
    if ledger.pointer != ptr || ledger.refs == 0 || actual != ptr {
        return Err(corrupt("logical block node identity mismatch"));
    }
    node.refs = ledger.refs;
    Ok(node)
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
struct View {
    id: u64,
    writable: bool,
    root: Option<NodeRef>,
    #[serde(default)]
    namespace: Option<namespace::NsRef>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
struct Lifecycle {
    next_id: u64,
    #[serde(default)]
    managed: bool,
    #[serde(default)]
    block_aggregate_version: u8,
    namespace_block_size: Option<u64>,
    #[serde(default)]
    strict_durability: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
struct RetiredNode {
    root: NodeRef,
    eligible_after: u64,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct RetiredPlacement {
    pub object: u64,
    pub placement: Placement,
    pub retired_at: u64,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PlacementOwner {
    pub object: u64,
    pub revision: u64,
    pub slot: usize,
    pub extent: PhysicalExtent,
}

fn verify_encoding(encoding: &FileBlock, plaintext: &[u8]) -> Result<()> {
    if encoding.raw_size != plaintext.len()
        || !ContentDigest::matches(plaintext, &encoding.raw_sha256)
    {
        return Err(invalid("encoding does not match verified object bytes"));
    }
    verify_placement(encoding)
}

/// Structural ownership validation shared by the external and native codec
/// paths. Content verification is deliberately performed before this step.
fn verify_placement(encoding: &FileBlock) -> Result<()> {
    if encoding.raw_size == 0 || encoding.stripe_id.is_empty() || encoding.shards.is_empty() {
        return Err(invalid("empty object encoding"));
    }
    let mut slots = BTreeSet::new();
    for shard in &encoding.shards {
        let Some(ShardLocation::RawExtent(extent)) = &shard.location else {
            return Err(invalid("object encoding requires raw extents"));
        };
        if extent.disk_id != shard.disk_id
            || extent.length == 0
            || extent.offset.checked_add(extent.length).is_none()
            || extent.length < shard.size as u64
            || !slots.insert(shard.slot)
        {
            return Err(invalid("invalid object shard extent or slot"));
        }
    }
    Ok(())
}

pub struct ObjectGraph {
    tree: TypedMetadata,
    namespace_hints: parking_lot::Mutex<namespace::ReadHints>,
    block_hint: parking_lot::Mutex<Option<(u64, NodeRef, NodeRef)>>,
}

impl ObjectGraph {
    /// Initialize a fresh, exclusively owned graph. Do not mix with a
    /// materialized image: that adapter cannot represent final object domains.
    pub fn initialize(tree: TypedMetadata) -> Result<Self> {
        Self::initialize_with(tree, false, TypedChanges::new(), None)
    }

    fn initialize_with(
        mut tree: TypedMetadata,
        managed: bool,
        mut changes: TypedChanges,
        namespace_block_size: Option<u64>,
    ) -> Result<Self> {
        let with_namespace = namespace_block_size.is_some();
        if namespace_block_size.is_some_and(|size| !managed::valid_namespace_block_size(size)) {
            return Err(invalid("unsupported namespace block size"));
        }
        if tree.txid() != 0
            || !tree
                .scan(&ScanWindow {
                    start: Bound::Unbounded,
                    end: Bound::Unbounded,
                    max_records: 1,
                    max_bytes: SCAN_BYTES,
                    order: ScanOrder::Ascending,
                })?
                .records
                .is_empty()
        {
            return Err(invalid("object graph requires unused metadata arena"));
        }
        let namespace = if with_namespace {
            let (ptr, node) =
                namespace::initial_root(unsafe { libc::geteuid() }, unsafe { libc::getegid() })?;
            changes.insert(namespace::node_key(2), Some(encode_binary_record(&node)?));
            changes.insert(
                namespace::node_ref_key(2),
                Some(encode_binary_record(&NodeLedger {
                    pointer: ptr.clone(),
                    refs: 1,
                })?),
            );
            Some(ptr)
        } else {
            None
        };
        changes.insert(
            lifecycle_key(),
            Some(encode_binary_record(&Lifecycle {
                next_id: if with_namespace { 3 } else { 2 },
                managed,
                block_aggregate_version: 1,
                namespace_block_size,
                strict_durability: false,
            })?),
        );
        changes.insert(
            view_key("live")?,
            Some(encode_binary_record(&View {
                id: 1,
                writable: true,
                root: None,
                namespace,
            })?),
        );
        tree.commit(&changes)?;
        Ok(Self {
            tree,
            namespace_hints: Default::default(),
            block_hint: Default::default(),
        })
    }

    pub fn open(tree: TypedMetadata) -> Result<Self> {
        Self::open_with(tree, false)
    }

    fn open_with(tree: TypedMetadata, managed: bool) -> Result<Self> {
        let state: Lifecycle = required(&tree, lifecycle_key())?;
        let live: View = required(&tree, view_key("live")?)?;
        if state.next_id < 2
            || live.id != 1
            || !live.writable
            || state.managed != managed
            || state.block_aggregate_version != 1
            || live.namespace.is_some() != state.namespace_block_size.is_some()
            || state
                .namespace_block_size
                .is_some_and(|size| !managed::valid_namespace_block_size(size))
        {
            return Err(corrupt("invalid object graph lifecycle or allocator mode"));
        }
        if let Some(root) = live.root {
            verified_node(&tree, root)?;
        }
        Ok(Self {
            tree,
            namespace_hints: Default::default(),
            block_hint: Default::default(),
        })
    }

    pub fn txid(&self) -> u64 {
        self.tree.txid()
    }
    pub fn root_hash(&self) -> [u8; 32] {
        self.tree.root_hash()
    }
    pub fn lookup(&self, view: &str, key: BlockKey) -> Result<Option<Mapping>> {
        if let Some(mapping) = self.tree.pending_mappings.get(&(view.to_owned(), key)) {
            return Ok(Some(*mapping));
        }
        let view: View = self
            .tree
            .cached_record(view_key(view)?, decode_record)?
            .ok_or_else(|| ArgosError::NotFound("logical view".into()))?;
        let Some(root) = view.root else {
            return Ok(None);
        };
        let mut next = Some(root);
        let cache = self.tree.runtime_cache && !self.tree.fenced;
        if cache {
            if let Some((revision, cached_root, leaf)) = *self.block_hint.lock() {
                if revision == self.tree.visible_revision()
                    && cached_root == root
                    && leaf.min <= key
                    && key <= leaf.max
                {
                    next = Some(leaf);
                }
            }
        }
        while let Some(ptr) = next {
            let node = verified_node(&self.tree, ptr)?;
            match node.body {
                NodeBody::Leaf(items) => {
                    if cache {
                        *self.block_hint.lock() = Some((self.tree.visible_revision(), root, ptr));
                    }
                    return Ok(items
                        .binary_search_by_key(&key, |(k, _)| *k)
                        .ok()
                        .map(|index| items[index].1));
                }
                NodeBody::Branch(children) => {
                    let index = children.partition_point(|child| child.max < key);
                    next = children
                        .get(index)
                        .filter(|child| child.min <= key)
                        .copied()
                }
            }
        }
        Ok(None)
    }
    fn verified_block_node(&self, ptr: NodeRef) -> Result<NodeBody> {
        let node = verified_node(&self.tree, ptr)?;
        Ok(node.body)
    }
    fn view_block_root(&self, view: &str) -> Result<Option<NodeRef>> {
        let record: View = self
            .tree
            .cached_record(view_key(view)?, decode_record)?
            .ok_or_else(|| ArgosError::NotFound("logical view".into()))?;
        Ok(record.root)
    }
    fn inode_sectors(&self, ptr: NodeRef, inode: u64, hint: &mut Option<NodeRef>) -> Result<u128> {
        if inode < ptr.min.inode || inode > ptr.max.inode {
            return Ok(0);
        }
        // Validate the root descriptor before using its aggregates. Child
        // descriptors are authenticated by the parent's content hash.
        let body = self.verified_block_node(ptr)?;
        if ptr.min.inode == inode && ptr.max.inode == inode {
            return Ok(ptr.mapped_sectors);
        }
        match body {
            NodeBody::Leaf(items) => {
                if ptr.min.inode < inode && inode < ptr.max.inode {
                    *hint = Some(ptr);
                }
                let start = items.partition_point(|(key, _)| key.inode < inode);
                let end = start + items[start..].partition_point(|(key, _)| key.inode == inode);
                Ok(items[start..end]
                    .iter()
                    .map(|(_, m)| m.length.div_ceil(512) as u128)
                    .sum())
            }
            NodeBody::Branch(children) => {
                let start = children.partition_point(|child| child.max.inode < inode);
                let end =
                    start + children[start..].partition_point(|child| child.min.inode <= inode);
                children[start..end].iter().try_fold(0u128, |sum, child| {
                    let count = if child.min.inode == inode && child.max.inode == inode {
                        child.mapped_sectors
                    } else {
                        self.inode_sectors(*child, inode, hint)?
                    };
                    sum.checked_add(count)
                        .ok_or_else(|| corrupt("allocated sector count overflow"))
                })
            }
        }
    }
    fn pending_inode_mappings(
        &self,
        view: &str,
        inode: u64,
    ) -> impl Iterator<Item = (BlockKey, Mapping)> + '_ {
        let lower = (view.to_owned(), BlockKey { inode, offset: 0 });
        let upper = (
            view.to_owned(),
            BlockKey {
                inode,
                offset: u64::MAX,
            },
        );
        self.tree
            .pending_mappings
            .range(lower..=upper)
            .map(|((_, key), mapping)| (*key, *mapping))
    }

    pub fn allocated_sectors(&self, view: &str, inode: u64) -> Result<u64> {
        let staged: u128 = self
            .pending_inode_mappings(view, inode)
            .map(|(_, m)| m.length.div_ceil(512) as u128)
            .sum();
        let Some(root) = self.view_block_root(view)? else {
            return u64::try_from(staged)
                .map_err(|_| corrupt("allocated sector count exceeds u64"));
        };
        let cache = self.tree.runtime_cache && !self.tree.fenced;
        let mut start = root;
        if cache {
            if let Some((revision, cached_root, leaf)) = *self.block_hint.lock() {
                // Strict interior: ordered, non-overlapping key ranges
                // prove no adjacent leaf can contain this inode's blocks.
                if revision == self.tree.visible_revision()
                    && cached_root == root
                    && leaf.min.inode < inode
                    && inode < leaf.max.inode
                {
                    start = leaf;
                }
            }
        }
        let mut hint = None;
        let count = self.inode_sectors(start, inode, &mut hint)?;
        if cache {
            if let Some(leaf) = hint {
                *self.block_hint.lock() = Some((self.tree.visible_revision(), root, leaf));
            }
        }
        u64::try_from(
            count
                .checked_add(staged)
                .ok_or_else(|| corrupt("allocated sector count overflow"))?,
        )
        .map_err(|_| corrupt("allocated sector count exceeds u64"))
    }
    fn next_data(&self, ptr: NodeRef, inode: u64, offset: u64) -> Result<Option<u64>> {
        if inode < ptr.min.inode
            || inode > ptr.max.inode
            || (ptr.max.inode == inode && ptr.last_end <= offset)
        {
            return Ok(None);
        }
        match self.verified_block_node(ptr)? {
            NodeBody::Leaf(items) => Ok(items.into_iter().find_map(|(key, m)| {
                (key.inode == inode && key.offset + m.length > offset)
                    .then_some(key.offset.max(offset))
            })),
            NodeBody::Branch(children) => {
                for child in children {
                    if let Some(next) = self.next_data(child, inode, offset)? {
                        return Ok(Some(next));
                    }
                }
                Ok(None)
            }
        }
    }
    // Return the end of the contiguous mapped prefix from offset.
    // Fully dense same-inode subtrees can be skipped by authenticated
    // byte count and boundary descriptors, regardless of file size.
    fn contiguous_end(&self, ptr: NodeRef, inode: u64, offset: u64) -> Result<u64> {
        if inode < ptr.min.inode
            || inode > ptr.max.inode
            || (ptr.max.inode == inode && ptr.last_end <= offset)
            || (ptr.min.inode == inode && ptr.min.offset > offset)
        {
            return Ok(offset);
        }
        let body = self.verified_block_node(ptr)?;
        if ptr.min.inode == inode
            && ptr.max.inode == inode
            && ptr.mapped_bytes == (ptr.last_end - ptr.min.offset) as u128
        {
            return Ok(ptr.last_end);
        }
        let mut end = offset;
        match body {
            NodeBody::Leaf(items) => {
                for (key, m) in items {
                    if key.inode != inode || key.offset + m.length <= end {
                        continue;
                    }
                    if key.offset > end {
                        break;
                    }
                    end = key.offset + m.length;
                }
            }
            NodeBody::Branch(children) => {
                for child in children {
                    if child.max.inode < inode || child.max.inode == inode && child.last_end <= end
                    {
                        continue;
                    }
                    if child.min.inode > inode || child.min.inode == inode && child.min.offset > end
                    {
                        break;
                    }
                    let next = self.contiguous_end(child, inode, end)?;
                    if next == end {
                        break;
                    }
                    end = next;
                    // A hole within this child must not be crossed.
                    if child.max.inode == inode && end < child.last_end {
                        break;
                    }
                }
            }
        }
        Ok(end)
    }
    pub fn seek_mapping(
        &self,
        view: &str,
        inode: u64,
        offset: u64,
        hole: bool,
    ) -> Result<Option<u64>> {
        let root = self.view_block_root(view)?;
        if hole {
            let mut end = if let Some(root) = root {
                self.contiguous_end(root, inode, offset)?
            } else {
                offset
            };
            // Appended ranges start beyond all canonical data for this
            // inode. A gap terminates the contiguous prefix immediately.
            for (key, mapping) in self.pending_inode_mappings(view, inode) {
                if key.offset > end {
                    break;
                }
                end = end.max(
                    key.offset
                        .checked_add(mapping.length)
                        .ok_or_else(|| corrupt("staged mapping overflow"))?,
                );
            }
            Ok(Some(end))
        } else {
            let canonical = if let Some(root) = root {
                self.next_data(root, inode, offset)?
            } else {
                None
            };
            let staged = self
                .pending_inode_mappings(view, inode)
                .find_map(|(key, mapping)| {
                    (key.offset.saturating_add(mapping.length) > offset)
                        .then_some(key.offset.max(offset))
                });
            Ok(canonical.into_iter().chain(staged).min())
        }
    }
    /// Resolve through the current global object table, never historical
    /// placement. The caller must eventually hold an I/O placement lease;
    /// this isolated engine has no raw allocator or concurrent data readers.
    pub fn resolve(&self, view: &str, key: BlockKey) -> Result<Option<Object>> {
        let Some(mapping) = self.lookup(view, key)? else {
            return Ok(None);
        };
        let object: Object = required(&self.tree, id_key(OBJECT, mapping.object))?;
        let refs: u64 = required(&self.tree, id_key(OBJECT_REF, mapping.object))?;
        if object.id != mapping.object || object.length != mapping.length || refs == 0 {
            return Err(corrupt("object mapping identity mismatch"));
        }
        Ok(Some(object))
    }
    /// Immutable view identity is independent of current object placement.
    pub fn view_digest(&self, name: &str) -> Result<Option<[u8; 32]>> {
        let view: View = required(&self.tree, view_key(name)?)?;
        Ok(view.root.map(|root| root.digest))
    }

    /// Decode and check an object under the graph's read borrow, so a local
    /// writer cannot retire its placement during this operation. A future
    /// volume integration must also hold a cross-session/backend I/O lease.
    pub fn read_verified(
        &self,
        view: &str,
        key: BlockKey,
        decode: impl FnOnce(&FileBlock) -> Result<Vec<u8>>,
    ) -> Result<Option<Vec<u8>>> {
        let Some(object) = self.resolve(view, key)? else {
            return Ok(None);
        };
        let data = decode(&object.placement.encoding)?;
        if data.len() as u64 != object.length || !ContentDigest::matches(&data, &object.digest) {
            return Err(ArgosError::Checksum(
                "logical object content verification failed".into(),
            ));
        }
        Ok(Some(data))
    }

    /// The device reverse index includes both current and retired placements.
    /// Ordered by physical offset, and independent of the number of views.
    pub fn member_placements(
        &self,
        disk: &str,
        after: Option<u64>,
        limit: usize,
    ) -> Result<(Vec<PlacementOwner>, bool)> {
        if !(1..=1024).contains(&limit) {
            return Err(invalid("placement page budget must be 1..1024"));
        }
        let prefix = placement_prefix(disk)?;
        let mut window = prefix_window(prefix.clone(), limit);
        if let Some(offset) = after {
            let mut bytes = prefix.as_bytes().to_vec();
            bytes.extend_from_slice(&offset.to_be_bytes());
            window.start = Bound::Excluded(TypedKey::from_bytes(bytes)?);
        }
        let page = self.tree.scan(&window)?;
        let owners = page
            .records
            .into_iter()
            .map(|(key, value)| {
                let owner: PlacementOwner = decode_record(&value)?;
                if owner.extent.disk_id != disk || placement_key(&owner.extent)? != key {
                    return Err(corrupt("invalid member placement identity"));
                }
                Ok(owner)
            })
            .collect::<Result<Vec<_>>>()?;
        Ok((owners, page.more))
    }

    pub fn object_references(&self, id: u64) -> Result<Option<u64>> {
        read(&self.tree, id_key(OBJECT_REF, id))
    }
    pub fn fork_view(&mut self, source: &str, name: &str, writable: bool) -> Result<u64> {
        let mut tx = edit::Edit::new(&self.tree)?;
        let source = tx.view(source)?;
        if tx.get::<View>(view_key(name)?)?.is_some() {
            return Err(ArgosError::AlreadyExists(name.into()));
        }
        let id = tx.id()?;
        if let Some(root) = source.root {
            tx.add_node_ref(root)?;
        }
        if let Some(ref root) = source.namespace {
            tx.ns_add_ref(root)?;
        }
        tx.put(
            view_key(name)?,
            &View {
                id,
                writable,
                root: source.root,
                namespace: source.namespace,
            },
        )?;
        let changes = tx.finish()?;
        self.tree.commit(&changes)?;
        Ok(id)
    }
    pub fn delete_view(&mut self, name: &str) -> Result<()> {
        if name == "live" {
            return Err(invalid("cannot delete active live view"));
        }
        let mut tx = edit::Edit::new(&self.tree)?;
        let view = tx.view(name)?;
        if let Some(root) = view.root {
            tx.retire_node(root)?;
        }
        if let Some(root) = view.namespace {
            tx.ns_retire(root)?;
        }
        tx.remove(view_key(name)?);
        {
            let changes = tx.finish()?;
            self.tree.commit(&changes).map(|_| ())
        }
    }
    /// Replace only a writable Block root with a retained view root.
    /// This is a logical block operation, not a complete filesystem rollback.
    pub fn rollback_blocks(&mut self, destination: &str, source: &str) -> Result<()> {
        let mut tx = edit::Edit::new(&self.tree)?;
        let source = tx.view(source)?;
        let mut destination_view = tx.view(destination)?;
        if !destination_view.writable {
            return Err(ArgosError::PermissionDenied(
                "immutable logical view".into(),
            ));
        }
        if destination_view.namespace.is_some() || source.namespace.is_some() {
            return Err(invalid("namespace views require full rollback"));
        }
        if destination_view.root == source.root {
            return Ok(());
        }
        if let Some(root) = source.root {
            tx.add_node_ref(root)?;
        }
        if let Some(root) = destination_view.root {
            tx.retire_node(root)?;
        }
        destination_view.root = source.root;
        tx.put(view_key(destination)?, &destination_view)?;
        let changes = tx.finish()?;
        self.tree.commit(&changes)?;
        Ok(())
    }

    /// Create an immutable content object and publish a whole-block mapping.
    /// The supplied verifier must read and decode the staged encoding. Actual
    /// data flush/verification and allocator reservation are external gates.
    pub fn write_new(
        &mut self,
        view: &str,
        key: BlockKey,
        mut encoding: FileBlock,
        verify: impl FnOnce(&FileBlock) -> Result<Vec<u8>>,
    ) -> Result<u64> {
        ContentDigest::validate_encoding(&self.tree, &encoding)?;
        verify_encoding(&encoding, &verify(&encoding)?)?;
        encoding.raw_offset = 0;
        let mut tx = edit::Edit::new(&self.tree)?;
        let id = tx.id()?;
        let object = Object {
            id,
            length: encoding.raw_size as u64,
            digest: encoding.raw_sha256.clone(),
            placement: Placement {
                revision: 1,
                written_txid: self.tree.txid() + 1,
                encoding,
            },
        };
        tx.index_placement(id, &object.placement)?;
        tx.put(id_key(OBJECT, id), &object)?;
        tx.put(id_key(OBJECT_REF, id), &0u64)?;
        tx.replace_mapping(
            view,
            key,
            Some(Mapping {
                object: id,
                length: object.length,
            }),
        )?;
        let changes = tx.finish()?;
        self.tree.commit(&changes)?;
        Ok(id)
    }
    pub fn share_object(&mut self, view: &str, key: BlockKey, id: u64) -> Result<()> {
        let mut tx = edit::Edit::new(&self.tree)?;
        let object: Object = tx.require(id_key(OBJECT, id))?;
        if object.id != id || tx.require::<u64>(id_key(OBJECT_REF, id))? == 0 {
            return Err(corrupt("cannot share unowned object"));
        }
        tx.replace_mapping(
            view,
            key,
            Some(Mapping {
                object: id,
                length: object.length,
            }),
        )?;
        {
            let changes = tx.finish()?;
            self.tree.commit(&changes).map(|_| ())
        }
    }
    pub fn unmap(&mut self, view: &str, key: BlockKey) -> Result<()> {
        let mut tx = edit::Edit::new(&self.tree)?;
        tx.replace_mapping(view, key, None)?;
        {
            let changes = tx.finish()?;
            self.tree.commit(&changes).map(|_| ())
        }
    }
    /// Relocate or re-encode a verified object. Retain the previous
    /// placement and its reverse ownership records; no physical free here.
    pub fn relocate(
        &mut self,
        id: u64,
        expected_revision: u64,
        mut encoding: FileBlock,
        verify: impl FnOnce(&FileBlock) -> Result<Vec<u8>>,
    ) -> Result<()> {
        ContentDigest::validate_encoding(&self.tree, &encoding)?;
        verify_encoding(&encoding, &verify(&encoding)?)?;
        encoding.raw_offset = 0;
        let mut tx = edit::Edit::new(&self.tree)?;
        let mut object: Object = tx.require(id_key(OBJECT, id))?;
        if object.id != id
            || object.placement.revision != expected_revision
            || tx.require::<u64>(id_key(OBJECT_REF, id))? == 0
        {
            return Err(ArgosError::Conflict(
                "object placement revision changed".into(),
            ));
        }
        if object.length != encoding.raw_size as u64 || object.digest != encoding.raw_sha256 {
            return Err(invalid("relocation changes immutable content"));
        }
        let revision = expected_revision
            .checked_add(1)
            .ok_or_else(|| corrupt("object placement revision exhausted"))?;
        let next = Placement {
            revision,
            written_txid: self.tree.txid() + 1,
            encoding,
        };
        tx.index_placement(id, &next)?;
        tx.retire_placement(id, object.placement)?;
        object.placement = next;
        tx.put(id_key(OBJECT, id), &object)?;
        {
            let changes = tx.finish()?;
            self.tree.commit(&changes).map(|_| ())
        }
    }
    /// Rotate the previous recovery root before processing retired edges.
    /// This is an engine-local barrier, not a substitute for a future
    /// volume-wide reader/writer/placement lease protocol.
    pub fn rotate(&mut self) -> Result<()> {
        self.tree.commit(&TypedChanges::new()).map(|_| ())
    }
    pub fn collect_nodes(&mut self, max_edges: usize) -> Result<usize> {
        let mut tx = edit::Edit::new(&self.tree)?;
        let done = Self::stage_collect_nodes(&mut tx, max_edges)?;
        if done > 0 {
            self.tree.commit(&tx.finish()?)?;
        }
        Ok(done)
    }
    fn stage_collect_nodes(tx: &mut edit::Edit<'_>, max_edges: usize) -> Result<usize> {
        if !(1..=128).contains(&max_edges) {
            return Err(invalid("logical GC budget must be 1..128"));
        }
        let mut done = 0;
        let tags: [u8; 2] = if tx.tree.txid().is_multiple_of(2) {
            *b"NS"
        } else {
            *b"SN"
        };
        for tag in tags {
            if done == max_edges {
                break;
            }
            let page = tx
                .tree
                .scan(&prefix_window(key(RETIRE, &[tag]), max_edges - done))?;
            for (key, value) in page.records {
                if tag == b'N' {
                    let record: RetiredNode = decode_record(&value)?;
                    if record.eligible_after > tx.tree.txid() {
                        break;
                    }
                    tx.release_node(record.root)?;
                } else {
                    let record: namespace::NsRetired = decode_record(&value)?;
                    if record.eligible_after > tx.tree.txid() {
                        break;
                    }
                    let mut descendants = GC_NAMESPACE_DESCENDANTS_PER_EDGE;
                    tx.ns_release_bounded(&record.root, &mut descendants)?;
                }
                tx.remove(key);
                done += 1;
            }
        }
        Ok(done)
    }
    pub fn retired_placements(
        &self,
        after: Option<u64>,
        limit: usize,
    ) -> Result<(Vec<(u64, RetiredPlacement)>, bool)> {
        let mut window = prefix_window(key(RETIRE, b"P"), limit);
        if let Some(id) = after {
            window.start = Bound::Excluded(retirement_key(b'P', id));
        }
        let page = self.tree.scan(&window)?;
        let entries = page
            .records
            .into_iter()
            .map(|(k, v)| {
                let id = u64::from_be_bytes(
                    k.as_bytes()
                        .get(3..)
                        .ok_or_else(|| corrupt("invalid retirement key"))?
                        .try_into()
                        .map_err(|_| corrupt("invalid retirement ID"))?,
                );
                Ok((id, decode_record(&v)?))
            })
            .collect::<Result<Vec<_>>>()?;
        Ok((entries, page.more))
    }

    pub fn audit(&self) -> Result<audit::AuditReport> {
        audit::run(&self.tree)
    }
}

/// Freeze the final typed inode changes into one sorted COW update per view.
/// The existing block/object overlay remains the transaction's base.
fn materialize_inodes(tree: &TypedMetadata) -> Result<super::ForegroundChanges<TypedKey>> {
    let mut grouped = BTreeMap::<String, BTreeMap<namespace::NsKey, namespace::NsValue>>::new();
    for ((view, id), inode) in &tree.pending_inodes {
        grouped.entry(view.clone()).or_default().insert(
            namespace::NsKey::Inode(*id),
            namespace::NsValue::Inode(Box::new(inode.clone())),
        );
    }
    for ((view, parent, name), id) in &tree.pending_entries {
        grouped.entry(view.clone()).or_default().insert(
            namespace::NsKey::Entry(*parent, name.clone()),
            namespace::NsValue::Entry(*id),
        );
    }
    let mut edit = edit::Edit::new(tree)?;
    for (view, updates) in grouped {
        edit.ns_materialize_batch(&view, updates)?;
    }
    let mapping_views: BTreeSet<_> = tree
        .pending_mappings
        .keys()
        .map(|(view, _)| view.clone())
        .collect();
    for view in mapping_views {
        edit.materialize_mappings(&view)?;
    }
    edit.finish_foreground()
}

#[cfg(test)]
#[test]
fn frozen_lifecycle_and_view_schema_bytes() {
    let lifecycle = Lifecycle {
        next_id: 7,
        managed: true,
        block_aggregate_version: 1,
        namespace_block_size: Some(65536),
        strict_durability: false,
    };
    let wire = encode_binary_record(&lifecycle).unwrap();
    assert_eq!(
        hex::encode(&wire),
        "4152563302000200080000000701010180800400"
    );
    assert_eq!(decode_record::<Lifecycle>(&wire).unwrap(), lifecycle);
    let view = View {
        id: 9,
        writable: true,
        root: None,
        namespace: None,
    };
    assert_eq!(
        hex::encode(encode_binary_record(&view).unwrap()),
        "41525633020002000400000009010000"
    );
}
