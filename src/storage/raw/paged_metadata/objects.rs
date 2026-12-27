//! Canonical logical block DAG and unified `BlockPtr` data ownership.
//!
//! Data blocks are represented directly by `BlockTree`'s compact, self-describing
//! `BlockPtr` inside `NodeBody::Leaf`, retiring the legacy `OBJECT` (domain 18)
//! table and per-shard `PLACEMENT` (domain 12) reverse index. `SHARED_REF`
//! (domain 19) is written sparsely only for deduplicated or snapshot-split blocks
//! with leaf-edge count >= 2. Scrub, missing-member rebuild, and member
//! evacuation traverse the block tree top-down using the same `BlockPtr` model
//! as metadata blocks.
use super::block_tree::ptr::{BlockDigestAlg, BlockPtr, ShardPtr};
use super::typed::{
    canonical_binary, decode_record, encode_binary_payload, encode_binary_record, encode_record,
};
use super::{ScanOrder, ScanWindow, TypedChanges, TypedKey, TypedMetadata};
use crate::error::{ArgosError, Result};
use crate::types::{FileBlock, Shard, ShardLocation, StorageTier};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::{
    cmp::Reverse,
    collections::{BTreeMap, BTreeSet, BinaryHeap},
    ops::Bound,
    sync::Arc,
};

pub(crate) mod audit;
mod digest;
mod edit;
use digest::ContentDigest;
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
/// Sparse shared-block leaf-edge refcount table: only populated when a
/// `DataBlock` (`ptr.block_id`) is referenced by >= 2 distinct `NodeBody::Leaf`
/// or pending mapping entries. Ordinary unshared blocks store 0 records here.
const SHARED_REF: u16 = 19;
const NODE: u16 = 20;
const RETIRE: u16 = 21;
const NODE_REF: u16 = 22;
const LIFECYCLE: u16 = 23;
const FANOUT: usize = 32;
const GC_NAMESPACE_DESCENDANTS_PER_EDGE: usize = 32;
/// Recursive unshared block-node teardown budget per commit so deleting large
/// files/trees drains in bulk (~4 GiB/commit at 64 KiB blocks) without
/// child-requeue amplification.
const GC_BLOCK_MAX_DESCENDANTS_PER_COMMIT: usize = 2048;
/// Max coalesced `(disk_id, offset, length)` spans per `RetiredExtents` record.
const RETIRED_EXTENTS_CHUNK_SPANS: usize = 4096;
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
        VIEW | NODE | NODE_REF | SHARED_REF | RETIRE | managed::REGION | managed::FREE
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
pub(super) fn retirement_key(tag: u8, id: u64) -> TypedKey {
    let mut suffix = [0; 9];
    suffix[0] = tag;
    suffix[1..].copy_from_slice(&id.to_be_bytes());
    key(RETIRE, &suffix)
}
pub(super) fn disk_key_suffix(disk: &str) -> Result<Vec<u8>> {
    if disk.is_empty() || disk.len() > 512 {
        return Err(invalid("invalid member disk ID"));
    }
    let mut suffix = (disk.len() as u16).to_be_bytes().to_vec();
    suffix.extend_from_slice(disk.as_bytes());
    Ok(suffix)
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

/// Unified inline data-block descriptor stored directly in `NodeBody::Leaf`.
///
/// Wraps `BlockTree`'s compact `BlockPtr` (carrying `block_id`, `birth_txid`,
/// `(k, m, shards)`, sizes, compression, checksum alg, encryption key epoch +
/// nonce, and content digest) together with stable logical object identity and
/// storage tier.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct DataBlock {
    pub object: u64,
    pub revision: u64,
    pub storage_class: StorageTier,
    pub ptr: BlockPtr,
    /// Only present for non-native external test encodings; `None` (1 byte
    /// discriminant) for all native managed Reed-Solomon blocks.
    pub external_layout: Option<(String, String)>,
}

impl DataBlock {
    pub fn length(&self) -> u64 {
        u64::from(self.ptr.logical_size)
    }

    pub fn block_id(&self) -> u64 {
        self.ptr.block_id
    }

    pub fn birth_txid(&self) -> u64 {
        self.ptr.birth_txid
    }

    pub fn key_epoch(&self) -> Option<u64> {
        (self.ptr.key_epoch != 0).then_some(self.ptr.key_epoch)
    }

    pub fn digest_string(&self) -> String {
        ContentDigest::format_bytes(self.ptr.digest_alg, &self.ptr.logical_digest)
    }

    pub fn validate(&self) -> Result<()> {
        if self.object == 0 || self.revision == 0 {
            return Err(corrupt("invalid data block identity"));
        }
        self.ptr.validate()?;
        if self.ptr.payload_digest != self.ptr.logical_digest {
            return Err(corrupt("data block digest mismatch"));
        }
        if let Some((ref layout_id, ref stripe_id)) = self.external_layout {
            if layout_id.is_empty()
                || stripe_id.is_empty()
                || layout_id.starts_with("managed-rs-v1:")
            {
                return Err(corrupt("invalid external data block layout"));
            }
        }
        Ok(())
    }

    pub fn from_file_block(
        object: u64,
        revision: u64,
        birth_txid: u64,
        block_id: u64,
        encoding: &FileBlock,
    ) -> Result<Self> {
        verify_placement(encoding)?;
        let (raw_alg, raw_digest) = ContentDigest::parse_bytes(&encoding.raw_sha256)?;
        let (k, m, key_epoch, nonce, external_layout) =
            if let Some(tail) = encoding.layout_id.strip_prefix("managed-rs-v1:") {
                let (k_str, m_str) = tail
                    .split_once(':')
                    .ok_or_else(|| invalid("invalid managed RS layout"))?;
                let k: u16 = k_str
                    .parse()
                    .map_err(|_| invalid("invalid managed RS data shards"))?;
                let m: u16 = m_str
                    .parse()
                    .map_err(|_| invalid("invalid managed RS parity shards"))?;
                let (epoch, nonce) = if encoding.encrypted {
                    let ep = encoding
                        .stripe_id
                        .strip_prefix("managed-rs-enc-v1:")
                        .and_then(|s| s.parse::<u64>().ok())
                        .filter(|&n| n > 0)
                        .ok_or_else(|| invalid("invalid encrypted object epoch"))?;
                    let nonce = hex::decode(&encoding.nonce_hex)
                        .map_err(|_| invalid("invalid encrypted object nonce"))?;
                    (ep, nonce)
                } else {
                    (0, Vec::new())
                };
                (k, m, epoch, nonce, None)
            } else {
                if encoding.encrypted {
                    return Err(invalid("external encrypted encoding unsupported"));
                }
                let k = u16::try_from(encoding.shards.len())
                    .map_err(|_| invalid("too many external shards"))?;
                (
                    k,
                    0u16,
                    0u64,
                    Vec::new(),
                    Some((encoding.layout_id.clone(), encoding.stripe_id.clone())),
                )
            };
        let mut shards = Vec::with_capacity(encoding.shards.len());
        for shard in &encoding.shards {
            let Some(ShardLocation::RawExtent(extent)) = &shard.location else {
                return Err(invalid("data block requires raw extent"));
            };
            let (s_alg, s_digest) = ContentDigest::parse_bytes(&shard.sha256)?;
            if s_alg != raw_alg {
                return Err(invalid("mixed digest algorithms within data block"));
            }
            shards.push(ShardPtr {
                slot: u16::try_from(shard.slot).map_err(|_| invalid("shard slot overflow"))?,
                disk_id: shard.disk_id.clone(),
                offset: extent.offset,
                length: extent.length,
                digest: s_digest,
            });
        }
        shards.sort_by_key(|s| s.slot);
        let logical_size = u32::try_from(encoding.raw_size)
            .map_err(|_| invalid("data block raw size overflow"))?;
        let physical_size = u32::try_from(encoding.compressed_size)
            .map_err(|_| invalid("data block compressed size overflow"))?;
        let shard_size = u32::try_from(encoding.shard_size)
            .map_err(|_| invalid("data block shard size overflow"))?;
        let ptr = BlockPtr {
            block_id,
            birth_txid,
            k,
            m,
            logical_size,
            physical_size,
            shard_size,
            compression: encoding.codec,
            digest_alg: raw_alg,
            key_epoch,
            nonce,
            payload_digest: raw_digest,
            logical_digest: raw_digest,
            shards,
        };
        let db = Self {
            object,
            revision,
            storage_class: encoding.storage_class,
            ptr,
            external_layout,
        };
        db.validate()?;
        Ok(db)
    }

    pub fn to_file_block(&self) -> FileBlock {
        let (layout_id, stripe_id) = match &self.external_layout {
            Some((l, s)) => (l.clone(), s.clone()),
            None => (
                format!("managed-rs-v1:{}:{}", self.ptr.k, self.ptr.m),
                if self.ptr.key_epoch > 0 {
                    format!("managed-rs-enc-v1:{}", self.ptr.key_epoch)
                } else {
                    "managed-rs-v1".into()
                },
            ),
        };
        let encrypted = self.ptr.key_epoch > 0;
        let nonce_hex = if encrypted {
            hex::encode(&self.ptr.nonce)
        } else {
            String::new()
        };
        let raw_sha256 = self.digest_string();
        let shards = self
            .ptr
            .shards
            .iter()
            .map(|s| Shard {
                slot: usize::from(s.slot),
                disk_id: s.disk_id.clone(),
                location: Some(ShardLocation::RawExtent(s.as_extent(self.ptr.block_id))),
                relpath: Default::default(),
                sha256: ContentDigest::format_bytes(self.ptr.digest_alg, &s.digest),
                checksum_block_size: 0,
                subblock_sha256: Vec::new(),
                size: self.ptr.shard_size as usize,
            })
            .collect();
        FileBlock {
            layout_id,
            stripe_id,
            raw_offset: 0,
            raw_size: self.ptr.logical_size as usize,
            raw_sha256,
            codec: self.ptr.compression,
            encrypted,
            nonce_hex,
            compressed_size: self.ptr.physical_size as usize,
            shard_size: self.ptr.shard_size as usize,
            shards,
            storage_class: self.storage_class,
        }
    }

    pub fn to_object(&self) -> Object {
        Object {
            id: self.object,
            length: self.length(),
            digest: self.digest_string(),
            placement: Placement {
                revision: self.revision,
                written_txid: self.ptr.birth_txid,
                encoding: self.to_file_block(),
            },
        }
    }

    /// Approximate in-memory size charge for deferred workset accounting.
    pub(super) fn workset_charge(&self) -> usize {
        std::mem::size_of::<Self>()
            + self.ptr.nonce.capacity()
            + self
                .ptr
                .shards
                .iter()
                .map(|s| std::mem::size_of::<ShardPtr>() + s.disk_id.capacity())
                .sum::<usize>()
            + 64
    }
}

/// Public in-memory placement view materialized on demand from `DataBlock`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Placement {
    pub revision: u64,
    #[serde(default)]
    pub written_txid: u64,
    pub encoding: FileBlock,
}

/// Public in-memory object view materialized on demand from `DataBlock`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Object {
    pub id: u64,
    pub length: u64,
    pub digest: String,
    pub placement: Placement,
}

/// Coalesced physical data extents retired at `retired_at`.
///
/// Adjacent extents on the same member are merged at retirement time so
/// unlinking a large file or repository writes a handful of tiny records
/// instead of one record per 64 KiB block, and reclamation returns contiguous
/// runs directly to `FREE`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct RetiredExtents {
    pub retired_at: u64,
    /// Distinct nonzero encryption key epochs represented in this batch.
    pub key_epochs: Vec<u64>,
    /// Highest `birth_txid` of any plaintext block retired in this batch.
    pub plaintext_max_txid: Option<u64>,
    /// Sorted, disjoint, coalesced `(disk_id, offset, length)` physical spans.
    pub extents: Vec<(String, u64, u64)>,
    /// Number of logical data block placements retired into this record.
    pub blocks: u64,
}

impl RetiredExtents {
    pub(super) fn validate_structure(&self) -> Result<()> {
        if self.retired_at == 0 || self.extents.is_empty() || self.blocks == 0 {
            return Err(corrupt("invalid retired extents record"));
        }
        if self.key_epochs.contains(&0) || self.key_epochs.windows(2).any(|p| p[0] >= p[1]) {
            return Err(corrupt("invalid retired extents key epochs"));
        }
        let mut prev: Option<(&str, u64)> = None;
        for (disk, offset, length) in &self.extents {
            if disk.is_empty() || *length == 0 {
                return Err(corrupt("invalid retired extent span"));
            }
            let end = offset
                .checked_add(*length)
                .ok_or_else(|| corrupt("retired extent end overflow"))?;
            if let Some((prev_disk, prev_end)) = prev {
                match prev_disk.cmp(disk.as_str()) {
                    std::cmp::Ordering::Greater => {
                        return Err(corrupt("unsorted retired extent disks"));
                    }
                    std::cmp::Ordering::Equal if *offset < prev_end => {
                        return Err(corrupt("overlapping retired extent spans"));
                    }
                    _ => {}
                }
            }
            prev = Some((disk.as_str(), end));
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
struct NodeRef {
    id: u64,
    /// Placement-independent Merkle digest covering logical mappings only
    /// (`BlockKey`, `object`, `logical_size`, `digest_alg`, `logical_digest`).
    /// Relocating/rekeying/evacuating a `BlockPtr` preserves `digest`.
    digest: [u8; 32],
    /// Canonical digest covering the full serialized `NodeBody` including
    /// physical `BlockPtr`s.
    body_digest: [u8; 32],
    min: BlockKey,
    max: BlockKey,
    last_end: u64,
    mapped_bytes: u128,
    mapped_sectors: u128,
    min_object: u64,
    max_object: u64,
    max_birth_txid: u64,
    level: u8,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
enum NodeBody {
    Leaf(Vec<(BlockKey, DataBlock)>),
    Branch(Vec<NodeRef>),
}

impl NodeBody {
    fn descriptor(&self, id: u64) -> Result<NodeRef> {
        self.descriptor_from_canonical(id, &canonical_binary(self)?)
    }

    fn descriptor_from_canonical(&self, id: u64, bytes: &[u8]) -> Result<NodeRef> {
        let (min, max, last_end, level, min_object, max_object, max_birth_txid) = match self {
            Self::Leaf(items) => {
                if items.is_empty() || items.len() > FANOUT {
                    return Err(corrupt("invalid logical block leaf"));
                }
                let mut min_obj = u64::MAX;
                let mut max_obj = 0u64;
                let mut max_birth = 0u64;
                for (k, db) in items {
                    db.validate()?;
                    let len = db.length();
                    if k.inode == 0 || len == 0 || k.offset.checked_add(len).is_none() {
                        return Err(corrupt("invalid logical block leaf entry"));
                    }
                    min_obj = min_obj.min(db.object);
                    max_obj = max_obj.max(db.object);
                    max_birth = max_birth.max(db.ptr.birth_txid);
                }
                if items.windows(2).any(|pair| {
                    pair[0].0 >= pair[1].0
                        || (pair[0].0.inode == pair[1].0.inode
                            && pair[0].0.offset.saturating_add(pair[0].1.length())
                                > pair[1].0.offset)
                }) {
                    return Err(corrupt("overlapping or unsorted logical block leaf"));
                }
                let last = items.last().unwrap();
                (
                    items[0].0,
                    last.0,
                    last.0.offset + last.1.length(),
                    0,
                    min_obj,
                    max_obj,
                    max_birth,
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
                            || c.min_object == 0
                            || c.min_object > c.max_object
                    })
                    || children.windows(2).any(|pair| {
                        pair[0].max >= pair[1].min
                            || (pair[0].max.inode == pair[1].min.inode
                                && pair[0].last_end > pair[1].min.offset)
                    })
                {
                    return Err(corrupt("invalid logical block branch"));
                }
                let min_obj = children.iter().map(|c| c.min_object).min().unwrap();
                let max_obj = children.iter().map(|c| c.max_object).max().unwrap();
                let max_birth = children.iter().map(|c| c.max_birth_txid).max().unwrap();
                (
                    children[0].min,
                    children.last().unwrap().max,
                    children.last().unwrap().last_end,
                    children[0]
                        .level
                        .checked_add(1)
                        .filter(|l| *l <= MAX_LEVEL)
                        .ok_or_else(|| corrupt("logical block height exceeds limit"))?,
                    min_obj,
                    max_obj,
                    max_birth,
                )
            }
        };
        let (mapped_bytes, mapped_sectors) = match self {
            Self::Leaf(items) => {
                items
                    .iter()
                    .try_fold((0u128, 0u128), |(bytes, sectors), (_, db)| -> Result<_> {
                        let len = db.length();
                        Ok((
                            bytes
                                .checked_add(len as u128)
                                .ok_or_else(|| corrupt("mapped byte count overflow"))?,
                            sectors
                                .checked_add(len.div_ceil(512) as u128)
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
        // Logical Merkle digest covers ONLY logical keys, object IDs, sizes,
        // and content digests — deliberately excluding node IDs and physical
        // shard placements so view_digest is invariant under relocation/rekey.
        let mut logical_hasher = blake3::Hasher::new();
        match self {
            Self::Leaf(items) => {
                logical_hasher.update(b"ArgosFS/BlockLeafLogical/v2\0");
                logical_hasher.update(&(items.len() as u32).to_le_bytes());
                for (k, db) in items {
                    logical_hasher.update(&k.inode.to_le_bytes());
                    logical_hasher.update(&k.offset.to_le_bytes());
                    logical_hasher.update(&db.object.to_le_bytes());
                    logical_hasher.update(&db.ptr.logical_size.to_le_bytes());
                    logical_hasher.update(&[db.ptr.digest_alg.to_wire()]);
                    logical_hasher.update(&db.ptr.logical_digest);
                }
            }
            Self::Branch(children) => {
                logical_hasher.update(b"ArgosFS/BlockBranchLogical/v2\0");
                logical_hasher.update(&[level]);
                logical_hasher.update(&(children.len() as u32).to_le_bytes());
                for child in children {
                    logical_hasher.update(&child.digest);
                }
            }
        }
        let digest = *logical_hasher.finalize().as_bytes();
        let body_digest = crate::util::digest_parts(&[
            b"ArgosFS/BlockNode/binary-v2\0",
            &id.to_be_bytes(),
            bytes,
        ]);
        Ok(NodeRef {
            id,
            digest,
            body_digest,
            min,
            max,
            last_end,
            mapped_bytes,
            mapped_sectors,
            min_object,
            max_object,
            max_birth_txid,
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

fn cached_block_body_shared(tree: &TypedMetadata, id: u64) -> Result<Arc<(NodeRef, Node)>> {
    tree.cached_verified_shared(id_key(NODE, id), |bytes| {
        let node: Node = decode_record(bytes)?;
        Ok((node.body.descriptor(id)?, node))
    })
}
fn cached_block_body(tree: &TypedMetadata, id: u64) -> Result<(NodeRef, Node)> {
    let shared = cached_block_body_shared(tree, id)?;
    Ok((shared.0, shared.1.clone()))
}
fn verified_node_shared(tree: &TypedMetadata, ptr: NodeRef) -> Result<Arc<(NodeRef, Node)>> {
    let node = cached_block_body_shared(tree, ptr.id)?;
    let ledger: NodeLedger<NodeRef> =
        tree.cached_verified(id_key(NODE_REF, ptr.id), decode_record)?;
    if ledger.pointer != ptr || ledger.refs == 0 || node.0 != ptr {
        return Err(corrupt("logical block node identity mismatch"));
    }
    Ok(node)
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
    // A coding group is bounded by MAX_SHARDS. A tiny stack-side vector
    // avoids allocating a BTreeSet node for every single-shard data block.
    // Slot numbering is deliberately not assumed to be contiguous: external
    // encodings use this validator too.
    let mut slots = Vec::with_capacity(encoding.shards.len());
    for shard in &encoding.shards {
        let Some(ShardLocation::RawExtent(extent)) = &shard.location else {
            return Err(invalid("object encoding requires raw extents"));
        };
        if extent.disk_id != shard.disk_id
            || extent.length == 0
            || extent.offset.checked_add(extent.length).is_none()
            || extent.length < shard.size as u64
            || slots.contains(&shard.slot)
        {
            return Err(invalid("invalid object shard extent or slot"));
        }
        slots.push(shard.slot);
    }
    Ok(())
}

/// Coalesce a list of `(disk_id, offset, length)` physical extents into sorted,
/// disjoint, adjacent-merged spans.
pub(super) fn coalesce_extents(
    mut spans: Vec<(String, u64, u64)>,
) -> Result<Vec<(String, u64, u64)>> {
    spans.sort_unstable_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    let mut merged: Vec<(String, u64, u64)> = Vec::with_capacity(spans.len());
    for (disk, offset, length) in spans {
        if length == 0 {
            continue;
        }
        let end = offset
            .checked_add(length)
            .ok_or_else(|| corrupt("coalesced extent end overflow"))?;
        if let Some(last) = merged.last_mut() {
            if last.0 == disk {
                let last_end = last
                    .1
                    .checked_add(last.2)
                    .ok_or_else(|| corrupt("coalesced extent end overflow"))?;
                if offset < last_end {
                    return Err(corrupt("overlapping retired data extents"));
                }
                if offset == last_end {
                    last.2 = end - last.1;
                    continue;
                }
            }
        }
        merged.push((disk, offset, length));
    }
    Ok(merged)
}

pub struct ObjectGraph {
    tree: TypedMetadata,
    namespace_hints: parking_lot::Mutex<namespace::ReadHints>,
    block_hint: parking_lot::Mutex<Option<(u64, NodeRef, NodeRef)>>,
}

impl ObjectGraph {
    /// Initialize a fresh, exclusively owned graph.
    pub fn initialize(tree: TypedMetadata) -> Result<Self> {
        let mut seed = TypedChanges::new();
        for arena in tree.block_tree().arenas() {
            let cap = tree.backend.capacity(&arena.disk_id)?;
            let start = arena.offset + arena.length;
            if cap.checked_sub(start).is_none() {
                return Err(invalid("member too small for block-tree region"));
            }
            let region = DataRegion {
                disk_id: arena.disk_id.clone(),
                start,
                end: cap,
                block_size: 4096,
                additional: Vec::new(),
            };
            for (key, value) in super::block_tree::metaslab::region_seed(&region)? {
                seed.insert(key, Some(value));
            }
        }
        Self::initialize_with(tree, false, seed, None)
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
        tree.block_tree_mut().set_reclaim_data_extents(managed);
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

    fn open_with(mut tree: TypedMetadata, managed: bool) -> Result<Self> {
        tree.block_tree_mut().set_reclaim_data_extents(managed);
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

    /// Look up the inline `DataBlock` (carrying `BlockPtr`) for `(view, key)`.
    /// Single tree lookup — no secondary `OBJECT` or `OBJECT_REF` fetch.
    pub fn lookup(&self, view: &str, key: BlockKey) -> Result<Option<DataBlock>> {
        if !self.tree.pending_mappings.is_empty() {
            if let Some(block) = self.tree.pending_mappings.get(&(view.to_owned(), key)) {
                return Ok(Some(block.clone()));
            }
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
            let node = verified_node_shared(&self.tree, ptr)?;
            match &node.1.body {
                NodeBody::Leaf(items) => {
                    if cache {
                        *self.block_hint.lock() = Some((self.tree.visible_revision(), root, ptr));
                    }
                    return Ok(items
                        .binary_search_by_key(&key, |(k, _)| *k)
                        .ok()
                        .map(|index| items[index].1.clone()));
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

    fn all_views(&self) -> Result<Vec<(String, View)>> {
        let mut views = Vec::new();
        let mut after: Option<TypedKey> = None;
        loop {
            let mut window = prefix_window(key(VIEW, b""), 256);
            if let Some(after) = after {
                window.start = Bound::Excluded(after);
            }
            let page = self.tree.scan(&window)?;
            for (record, value) in &page.records {
                if record.as_bytes().len() <= 2 {
                    continue;
                }
                let name = std::str::from_utf8(&record.as_bytes()[2..])
                    .map_err(|_| corrupt("invalid view name"))?
                    .to_string();
                views.push((name, decode_record(value)?));
            }
            let Some(last) = page.records.last().map(|(k, _)| k.clone()) else {
                break;
            };
            after = Some(last);
            if !page.more {
                break;
            }
        }
        Ok(views)
    }

    /// Find any live/snapshot `DataBlock` matching `object_id`, pruning entire
    /// subtrees outside `[min_object, max_object]`.
    pub(super) fn find_data_block_by_object(&self, object_id: u64) -> Result<Option<DataBlock>> {
        if object_id == 0 {
            return Ok(None);
        }
        for db in self.tree.pending_mappings.values() {
            if db.object == object_id {
                return Ok(Some(db.clone()));
            }
        }
        let views = self.all_views()?;
        let mut stack: Vec<NodeRef> = views.into_iter().filter_map(|(_, v)| v.root).collect();
        let mut seen = BTreeSet::new();
        while let Some(ptr) = stack.pop() {
            if object_id < ptr.min_object || object_id > ptr.max_object || !seen.insert(ptr.id) {
                continue;
            }
            match self.verified_block_node(ptr)? {
                NodeBody::Branch(children) => {
                    for child in children {
                        if object_id >= child.min_object && object_id <= child.max_object {
                            stack.push(child);
                        }
                    }
                }
                NodeBody::Leaf(items) => {
                    for (_, db) in items {
                        if db.object == object_id {
                            return Ok(Some(db));
                        }
                    }
                }
            }
        }
        Ok(None)
    }

    /// Top-down pruned page of distinct `DataBlock`s ordered by `object` ID
    /// in `(after, end]`, deduplicating shared subtrees across all views.
    pub(super) fn data_blocks_page(
        &self,
        after: Option<u64>,
        end: Option<u64>,
        budget: usize,
    ) -> Result<(Vec<DataBlock>, bool)> {
        if !(1..=1024).contains(&budget) {
            return Err(invalid("object maintenance budget must be 1..1024"));
        }
        let lower = after.unwrap_or(0);
        let upper = end.unwrap_or(u64::MAX);
        if lower >= upper {
            return Ok((Vec::new(), false));
        }

        #[derive(Eq, PartialEq)]
        struct QueueNode {
            min_object: u64,
            id: u64,
            ptr: NodeRef,
        }
        impl Ord for QueueNode {
            fn cmp(&self, other: &Self) -> std::cmp::Ordering {
                self.min_object
                    .cmp(&other.min_object)
                    .then_with(|| self.id.cmp(&other.id))
            }
        }
        impl PartialOrd for QueueNode {
            fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
                Some(self.cmp(other))
            }
        }

        let mut candidates = BTreeMap::<u64, DataBlock>::new();
        for db in self.tree.pending_mappings.values() {
            if db.object > lower && db.object <= upper {
                candidates.entry(db.object).or_insert_with(|| db.clone());
                while candidates.len() > budget + 1 {
                    candidates.pop_last();
                }
            }
        }

        let views = self.all_views()?;
        let mut heap = BinaryHeap::<Reverse<QueueNode>>::new();
        let mut seen = BTreeSet::new();
        for (_, view) in views {
            if let Some(root) = view.root {
                if root.max_object > lower && root.min_object <= upper && seen.insert(root.id) {
                    heap.push(Reverse(QueueNode {
                        min_object: root.min_object,
                        id: root.id,
                        ptr: root,
                    }));
                }
            }
        }

        while let Some(Reverse(q)) = heap.pop() {
            // Once we already have `budget + 1` distinct objects strictly
            // smaller than `q.min_object`, no remaining subtree can displace
            // our top `budget` results or change `more`.
            if candidates.len() > budget {
                let cutoff = *candidates.keys().next_back().unwrap();
                if q.min_object >= cutoff {
                    break;
                }
            }
            match self.verified_block_node(q.ptr)? {
                NodeBody::Branch(children) => {
                    for child in children {
                        if child.max_object > lower
                            && child.min_object <= upper
                            && seen.insert(child.id)
                        {
                            heap.push(Reverse(QueueNode {
                                min_object: child.min_object,
                                id: child.id,
                                ptr: child,
                            }));
                        }
                    }
                }
                NodeBody::Leaf(items) => {
                    for (_, db) in items {
                        if db.object > lower && db.object <= upper {
                            candidates.entry(db.object).or_insert(db);
                            while candidates.len() > budget + 1 {
                                candidates.pop_last();
                            }
                        }
                    }
                }
            }
        }

        let more = candidates.len() > budget;
        if more {
            candidates.pop_last();
        }
        Ok((candidates.into_values().collect(), more))
    }

    /// Top-down block-tree traversal visiting every distinct live/snapshot
    /// `DataBlock` once, optionally filtering to blocks with
    /// `birth_txid >= min_birth_txid` (ZFS-style birth-txid-bounded resilver).
    pub(super) fn visit_all_data_blocks(
        &self,
        min_birth_txid: Option<u64>,
        mut visit: impl FnMut(&DataBlock) -> Result<()>,
    ) -> Result<()> {
        let mut seen_blocks = BTreeSet::new();
        for db in self.tree.pending_mappings.values() {
            if min_birth_txid.is_none_or(|min| db.ptr.birth_txid >= min)
                && seen_blocks.insert(db.ptr.block_id)
            {
                visit(db)?;
            }
        }
        let views = self.all_views()?;
        let mut stack: Vec<NodeRef> = views.into_iter().filter_map(|(_, v)| v.root).collect();
        let mut seen_nodes = BTreeSet::new();
        while let Some(ptr) = stack.pop() {
            if min_birth_txid.is_some_and(|min| ptr.max_birth_txid < min)
                || !seen_nodes.insert(ptr.id)
            {
                continue;
            }
            match self.verified_block_node(ptr)? {
                NodeBody::Branch(children) => {
                    for child in children.into_iter().rev() {
                        if min_birth_txid.is_none_or(|min| child.max_birth_txid >= min) {
                            stack.push(child);
                        }
                    }
                }
                NodeBody::Leaf(items) => {
                    for (_, db) in items {
                        if min_birth_txid.is_none_or(|min| db.ptr.birth_txid >= min)
                            && seen_blocks.insert(db.ptr.block_id)
                        {
                            visit(&db)?;
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// True if any named view or pending mapping holds at least one data block.
    pub(super) fn has_any_data_blocks(&self) -> Result<bool> {
        if !self.tree.pending_mappings.is_empty() {
            return Ok(true);
        }
        Ok(self.all_views()?.into_iter().any(|(_, v)| v.root.is_some()))
    }

    /// True if any live, snapshot, retired-node, or retired-extent record
    /// references `disk`.
    pub(super) fn has_data_on_disk(&self, disk: &str) -> Result<bool> {
        let mut found = false;
        self.visit_all_data_blocks(None, |db| {
            if db.ptr.uses_disk(disk) {
                found = true;
            }
            Ok(())
        })?;
        if found {
            return Ok(true);
        }
        // Also check pending retired nodes and retired extents.
        let mut after_node: Option<TypedKey> = None;
        let mut seen_nodes = BTreeSet::new();
        loop {
            let mut window = prefix_window(key(RETIRE, b"N"), 256);
            if let Some(after) = after_node {
                window.start = Bound::Excluded(after);
            }
            let page = self.tree.scan(&window)?;
            let mut stack = Vec::new();
            for (_, v) in &page.records {
                let rec: RetiredNode = decode_record(v)?;
                stack.push(rec.root);
            }
            while let Some(ptr) = stack.pop() {
                if !seen_nodes.insert(ptr.id) {
                    continue;
                }
                match self.verified_block_node(ptr)? {
                    NodeBody::Branch(children) => stack.extend(children),
                    NodeBody::Leaf(items) => {
                        if items.iter().any(|(_, db)| db.ptr.uses_disk(disk)) {
                            return Ok(true);
                        }
                    }
                }
            }
            let Some(last) = page.records.last().map(|(k, _)| k.clone()) else {
                break;
            };
            after_node = Some(last);
            if !page.more {
                break;
            }
        }
        let mut after_ext = None;
        loop {
            let (batch, more) = self.retired_extents(after_ext, 128)?;
            for (id, rec) in batch {
                if rec.extents.iter().any(|(d, _, _)| d == disk) {
                    return Ok(true);
                }
                after_ext = Some(id);
            }
            if !more {
                break;
            }
        }
        Ok(false)
    }

    /// Fast O(log N) check whether any retirement record exists in `RETIRE`.
    pub(super) fn has_retired(&self) -> Result<bool> {
        let page = self.tree.scan(&prefix_window(key(RETIRE, b""), 1))?;
        Ok(!page.records.is_empty())
    }

    fn inode_sectors(&self, ptr: NodeRef, inode: u64, hint: &mut Option<NodeRef>) -> Result<u128> {
        if inode < ptr.min.inode || inode > ptr.max.inode {
            return Ok(0);
        }
        let node = verified_node_shared(&self.tree, ptr)?;
        if ptr.min.inode == inode && ptr.max.inode == inode {
            return Ok(ptr.mapped_sectors);
        }
        match &node.1.body {
            NodeBody::Leaf(items) => {
                if ptr.min.inode < inode && inode < ptr.max.inode {
                    *hint = Some(ptr);
                }
                let start = items.partition_point(|(key, _)| key.inode < inode);
                let end = start + items[start..].partition_point(|(key, _)| key.inode == inode);
                Ok(items[start..end]
                    .iter()
                    .map(|(_, db)| db.length().div_ceil(512) as u128)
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
    fn pending_inode_mappings<'a>(
        &'a self,
        view: &str,
        inode: u64,
    ) -> impl Iterator<Item = (BlockKey, &'a DataBlock)> + 'a {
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
            .map(|((_, key), db)| (*key, db))
    }

    pub fn allocated_sectors(&self, view: &str, inode: u64) -> Result<u64> {
        let staged: u128 = self
            .pending_inode_mappings(view, inode)
            .map(|(_, db)| db.length().div_ceil(512) as u128)
            .sum();
        let Some(root) = self.view_block_root(view)? else {
            return u64::try_from(staged)
                .map_err(|_| corrupt("allocated sector count exceeds u64"));
        };
        let cache = self.tree.runtime_cache && !self.tree.fenced;
        let mut start = root;
        if cache {
            if let Some((revision, cached_root, leaf)) = *self.block_hint.lock() {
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
        match &verified_node_shared(&self.tree, ptr)?.1.body {
            NodeBody::Leaf(items) => Ok(items.iter().find_map(|(key, db)| {
                (key.inode == inode && key.offset + db.length() > offset)
                    .then_some(key.offset.max(offset))
            })),
            NodeBody::Branch(children) => {
                for child in children {
                    if let Some(next) = self.next_data(*child, inode, offset)? {
                        return Ok(Some(next));
                    }
                }
                Ok(None)
            }
        }
    }
    fn contiguous_end(&self, ptr: NodeRef, inode: u64, offset: u64) -> Result<u64> {
        if inode < ptr.min.inode
            || inode > ptr.max.inode
            || (ptr.max.inode == inode && ptr.last_end <= offset)
            || (ptr.min.inode == inode && ptr.min.offset > offset)
        {
            return Ok(offset);
        }
        let node = verified_node_shared(&self.tree, ptr)?;
        if ptr.min.inode == inode
            && ptr.max.inode == inode
            && ptr.mapped_bytes == (ptr.last_end - ptr.min.offset) as u128
        {
            return Ok(ptr.last_end);
        }
        let mut end = offset;
        match &node.1.body {
            NodeBody::Leaf(items) => {
                for (key, db) in items {
                    if key.inode != inode || key.offset + db.length() <= end {
                        continue;
                    }
                    if key.offset > end {
                        break;
                    }
                    end = key.offset + db.length();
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
                    let next = self.contiguous_end(*child, inode, end)?;
                    if next == end {
                        break;
                    }
                    end = next;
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
            for (key, db) in self.pending_inode_mappings(view, inode) {
                if key.offset > end {
                    break;
                }
                end = end.max(
                    key.offset
                        .checked_add(db.length())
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
                .find_map(|(key, db)| {
                    (key.offset.saturating_add(db.length()) > offset)
                        .then_some(key.offset.max(offset))
                });
            Ok(canonical.into_iter().chain(staged).min())
        }
    }

    /// Resolve the inline `DataBlock` as an `Object` descriptor. No secondary
    /// `OBJECT` or `OBJECT_REF` lookup is performed.
    pub fn resolve(&self, view: &str, key: BlockKey) -> Result<Option<Object>> {
        Ok(self.lookup(view, key)?.map(|db| db.to_object()))
    }

    /// Immutable view identity is independent of current physical placement.
    pub fn view_digest(&self, name: &str) -> Result<Option<[u8; 32]>> {
        let view: View = required(&self.tree, view_key(name)?)?;
        Ok(view.root.map(|root| root.digest))
    }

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

    /// Leaf-edge reference count for `object_id` across all views (`None` if
    /// no live or snapshot view references `object_id`).
    pub fn object_references(&self, id: u64) -> Result<Option<u64>> {
        let Some(db) = self.find_data_block_by_object(id)? else {
            return Ok(None);
        };
        let sparse: Option<u64> = read(&self.tree, id_key(SHARED_REF, db.ptr.block_id))?;
        Ok(Some(sparse.unwrap_or(1)))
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

    /// Create an immutable content block and publish its inline `BlockPtr`
    /// mapping directly in `NodeBody::Leaf`.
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
        let db = DataBlock::from_file_block(id, 1, self.tree.staging_txid() + 1, id, &encoding)?;
        tx.register_new_data_block(db.ptr.block_id);
        tx.replace_mapping(view, key, Some(db))?;
        let changes = tx.finish()?;
        self.tree.commit(&changes)?;
        Ok(id)
    }

    pub fn share_object(&mut self, view: &str, key: BlockKey, id: u64) -> Result<()> {
        let db = self
            .find_data_block_by_object(id)?
            .ok_or_else(|| corrupt("cannot share unowned object"))?;
        let mut tx = edit::Edit::new(&self.tree)?;
        tx.replace_mapping(view, key, Some(db))?;
        let changes = tx.finish()?;
        self.tree.commit(&changes).map(|_| ())
    }

    pub fn unmap(&mut self, view: &str, key: BlockKey) -> Result<()> {
        let mut tx = edit::Edit::new(&self.tree)?;
        tx.replace_mapping(view, key, None)?;
        let changes = tx.finish()?;
        self.tree.commit(&changes).map(|_| ())
    }

    /// Relocate or re-encode a verified object across all views by updating
    /// its inline `BlockPtr` in place (COW) while preserving `view_digest`.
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
        let current = self
            .find_data_block_by_object(id)?
            .ok_or_else(|| ArgosError::Conflict("object placement revision changed".into()))?;
        if current.object != id || current.revision != expected_revision {
            return Err(ArgosError::Conflict(
                "object placement revision changed".into(),
            ));
        }
        if current.length() != encoding.raw_size as u64
            || current.digest_string() != encoding.raw_sha256
        {
            return Err(invalid("relocation changes immutable content"));
        }
        let revision = expected_revision
            .checked_add(1)
            .ok_or_else(|| corrupt("object placement revision exhausted"))?;
        let mut tx = edit::Edit::new(&self.tree)?;
        let new_block_id = tx.id()?;
        let next = DataBlock::from_file_block(
            id,
            revision,
            self.tree.staging_txid() + 1,
            new_block_id,
            &encoding,
        )?;
        tx.rewrite_data_blocks(&BTreeMap::from([(current.ptr.block_id, next)]))?;
        let changes = tx.finish()?;
        self.tree.commit(&changes).map(|_| ())
    }

    /// Rotate the previous recovery root before processing retired edges.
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
        let mut total_block_descendants = GC_BLOCK_MAX_DESCENDANTS_PER_COMMIT;
        let tags: [u8; 2] = if tx.tree.staging_txid().is_multiple_of(2) {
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
                    tx.release_mature_node_bounded(record.root, &mut total_block_descendants)?;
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
                if tag == b'N' && total_block_descendants == 0 {
                    break;
                }
            }
        }
        Ok(done)
    }

    pub fn retired_extents(
        &self,
        after: Option<u64>,
        limit: usize,
    ) -> Result<(Vec<(u64, RetiredExtents)>, bool)> {
        let mut window = prefix_window(key(RETIRE, b"E"), limit);
        if let Some(id) = after {
            window.start = Bound::Excluded(retirement_key(b'E', id));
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
                let rec: RetiredExtents = decode_record(&v)?;
                rec.validate_structure()?;
                Ok((id, rec))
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
