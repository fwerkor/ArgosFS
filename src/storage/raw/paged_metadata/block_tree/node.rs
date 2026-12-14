//! 64 KiB copy-on-write metadata B-tree nodes addressed by `BlockPtr`.
//!
//! Each node carries full child `BlockPtr`s in its physical image (so every
//! physical shard location, EC layout, and birth txid is authenticated by the
//! parent's `payload_digest`), while its `logical_digest` covers only logical
//! keys, values, and child `logical_digest`s (so relocating or re-encoding a
//! block under a new EC layout preserves its Merkle logical identity).
use super::ptr::{BlockDigestAlg, BlockPtr};
use crate::error::{ArgosError, Result};
use crate::storage::raw::paged_metadata::wire::{TreeKey, TypedKey, MAX_LEVEL, MAX_VALUE};

pub(crate) const NODE_MAGIC: &[u8; 8] = b"ARGBN004";
pub(crate) const LEAF_CAPACITY: usize = 16 * 1024;
pub(crate) const BRANCH_CAPACITY: usize = 64 * 1024;
pub(crate) const INLINE_MAX: usize = 4096;
pub(crate) const BLOB_MAX: usize = 60 * 1024;
pub(super) const HEADER_LEN: usize = 16;

fn corrupt(message: impl Into<String>) -> ArgosError {
    ArgosError::CorruptedMetadata(message.into())
}

fn seal_node(kind: u8, level: u8, count: usize, body: Vec<u8>) -> Vec<u8> {
    let mut out = Vec::with_capacity(HEADER_LEN + body.len());
    out.extend_from_slice(NODE_MAGIC);
    out.push(kind);
    out.push(level);
    out.extend_from_slice(&(count as u16).to_le_bytes());
    out.extend_from_slice(&(body.len() as u32).to_le_bytes());
    out.extend_from_slice(&body);
    out
}

fn push_both(
    physical: &mut Vec<u8>,
    logical: &mut Option<&mut Vec<u8>>,
    write_physical: bool,
    bytes: &[u8],
) {
    if write_physical {
        physical.extend_from_slice(bytes);
    }
    if let Some(logical) = logical.as_mut() {
        logical.extend_from_slice(bytes);
    }
}

fn push_ptr(
    physical: &mut Vec<u8>,
    logical: &mut Option<&mut Vec<u8>>,
    check: bool,
    ptr: &BlockPtr,
) -> Result<()> {
    if let Some(logical) = logical.as_mut() {
        logical.extend_from_slice(&ptr.logical_digest);
    }
    if check {
        ptr.validate()?;
        ptr.encode(physical);
    }
    Ok(())
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum BlockValue {
    Inline(Vec<u8>),
    Blob { len: usize, first: BlockPtr },
    Snapshot { txid: u64, root: BlockPtr },
}

impl BlockValue {
    pub fn encoded_len(&self) -> usize {
        1 + match self {
            Self::Inline(bytes) => 4 + bytes.len(),
            Self::Blob { first, .. } => 4 + first.encoded_len(),
            Self::Snapshot { root, .. } => 8 + root.encoded_len(),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum BlockNode {
    Leaf(Vec<(TypedKey, BlockValue)>),
    Branch {
        level: u8,
        children: Vec<(TypedKey, BlockPtr)>,
    },
    Catalog(Vec<(u16, BlockPtr)>),
    Blob {
        next: Option<BlockPtr>,
        data: Vec<u8>,
    },
}

impl BlockNode {
    pub fn level(&self) -> Option<u8> {
        match self {
            Self::Leaf(_) => Some(0),
            Self::Branch { level, .. } => Some(*level),
            Self::Catalog(_) | Self::Blob { .. } => None,
        }
    }

    pub fn max_key(&self) -> Option<TypedKey> {
        match self {
            Self::Leaf(entries) => entries.last().map(|(k, _)| k.clone()),
            Self::Branch { children, .. } => children.last().map(|(k, _)| k.clone()),
            Self::Catalog(_) | Self::Blob { .. } => None,
        }
    }

    pub fn children(&self) -> Vec<&BlockPtr> {
        match self {
            Self::Leaf(entries) => entries
                .iter()
                .filter_map(|(_, v)| match v {
                    BlockValue::Inline(_) => None,
                    BlockValue::Blob { first, .. } => Some(first),
                    BlockValue::Snapshot { root, .. } => Some(root),
                })
                .collect(),
            Self::Branch { children, .. } => children.iter().map(|(_, p)| p).collect(),
            Self::Catalog(roots) => roots.iter().map(|(_, p)| p).collect(),
            Self::Blob { next, .. } => next.iter().collect(),
        }
    }

    pub fn encoded_body_len(&self) -> usize {
        match self {
            Self::Leaf(entries) => entries
                .iter()
                .map(|(k, v)| k.encoded_len() + v.encoded_len())
                .sum(),
            Self::Branch { children, .. } => children
                .iter()
                .map(|(k, p)| k.encoded_len() + p.encoded_len())
                .sum(),
            Self::Catalog(roots) => roots.iter().map(|(_, p)| 2 + p.encoded_len()).sum(),
            Self::Blob { next, data } => {
                1 + next.as_ref().map_or(0, BlockPtr::encoded_len) + 4 + data.len()
            }
        }
    }

    pub fn fits(&self) -> bool {
        let count = match self {
            Self::Leaf(e) => e.len(),
            Self::Branch { children, .. } => children.len(),
            Self::Catalog(r) => r.len(),
            Self::Blob { .. } => 1,
        };
        // Always allow a 1-entry/1-child node to fit even if its BlockPtrs are
        // large; leaves target 16 KiB to minimize COW write amplification and
        // branches target 64 KiB for high fanout.
        if count <= 1 {
            return true;
        }
        let limit = match self {
            Self::Leaf(_) => LEAF_CAPACITY,
            _ => BRANCH_CAPACITY,
        };
        HEADER_LEN + self.encoded_body_len() <= limit
    }

    pub fn combine(self, other: Self) -> Result<Self> {
        match (self, other) {
            (Self::Leaf(mut left), Self::Leaf(right)) => {
                left.extend(right);
                Ok(Self::Leaf(left))
            }
            (
                Self::Branch {
                    level,
                    mut children,
                },
                Self::Branch {
                    level: other_level,
                    children: right,
                },
            ) if level == other_level => {
                children.extend(right);
                Ok(Self::Branch { level, children })
            }
            _ => Err(corrupt(
                "block node siblings have incompatible types/levels",
            )),
        }
    }

    pub fn split(self) -> Result<(Self, Self)> {
        match self {
            Self::Leaf(mut entries) if entries.len() > 1 => {
                let total: usize = entries
                    .iter()
                    .map(|(k, v)| k.encoded_len() + v.encoded_len())
                    .sum();
                let mut left = 0usize;
                let mut index = 0usize;
                while index + 1 < entries.len() && left < total / 2 {
                    let next =
                        left + entries[index].0.encoded_len() + entries[index].1.encoded_len();
                    if index > 0 && next.abs_diff(total / 2) >= left.abs_diff(total / 2) {
                        break;
                    }
                    left = next;
                    index += 1;
                }
                let right = entries.split_off(index);
                Ok((Self::Leaf(entries), Self::Leaf(right)))
            }
            Self::Branch {
                level,
                mut children,
            } if children.len() > 1 => {
                let total: usize = children
                    .iter()
                    .map(|(k, p)| k.encoded_len() + p.encoded_len())
                    .sum();
                let mut left = 0usize;
                let mut index = 0usize;
                while index + 1 < children.len() && left < total / 2 {
                    let next =
                        left + children[index].0.encoded_len() + children[index].1.encoded_len();
                    if index > 0 && next.abs_diff(total / 2) >= left.abs_diff(total / 2) {
                        break;
                    }
                    left = next;
                    index += 1;
                }
                let right = children.split_off(index);
                Ok((
                    Self::Branch { level, children },
                    Self::Branch {
                        level,
                        children: right,
                    },
                ))
            }
            _ => Err(corrupt("unsplittable metadata block node")),
        }
    }

    fn encode_body(&self) -> Result<Vec<u8>> {
        let mut physical = Vec::new();
        let (kind, level, count) = self.write_body(&mut physical, None, true)?;
        Ok(seal_node(kind, level, count, physical))
    }

    /// One walk writes the physical image and, when `logical` is set, the
    /// address-independent image. Pointer sites are the only bytes that differ.
    fn write_body(
        &self,
        physical: &mut Vec<u8>,
        mut logical: Option<&mut Vec<u8>>,
        check_ptrs: bool,
    ) -> Result<(u8, u8, usize)> {
        let (kind, level, count) = match self {
            Self::Leaf(entries) => {
                if entries.is_empty() || !entries.windows(2).all(|p| p[0].0 < p[1].0) {
                    return Err(corrupt("invalid block leaf keys"));
                }
                for (key, value) in entries {
                    if check_ptrs {
                        key.encode_key(physical);
                    }
                    if let Some(logical) = logical.as_mut() {
                        key.encode_key(logical);
                    }
                    if (key.domain_id() == Some(super::super::SNAPSHOT_DOMAIN))
                        != matches!(value, BlockValue::Snapshot { .. })
                    {
                        return Err(corrupt("snapshot value outside reserved snapshot domain"));
                    }
                    match value {
                        BlockValue::Inline(bytes) => {
                            if bytes.len() > INLINE_MAX {
                                return Err(corrupt("oversized inline block value"));
                            }
                            push_both(physical, &mut logical, check_ptrs, &[0]);
                            push_both(
                                physical,
                                &mut logical,
                                check_ptrs,
                                &(bytes.len() as u32).to_le_bytes(),
                            );
                            push_both(physical, &mut logical, check_ptrs, bytes);
                        }
                        BlockValue::Blob { len, first } => {
                            if *len <= INLINE_MAX || *len > MAX_VALUE {
                                return Err(corrupt("invalid block blob value length"));
                            }
                            push_both(physical, &mut logical, check_ptrs, &[1]);
                            push_both(
                                physical,
                                &mut logical,
                                check_ptrs,
                                &(*len as u32).to_le_bytes(),
                            );
                            push_ptr(physical, &mut logical, check_ptrs, first)?;
                        }
                        BlockValue::Snapshot { txid, root } => {
                            push_both(physical, &mut logical, check_ptrs, &[2]);
                            push_both(physical, &mut logical, check_ptrs, &txid.to_le_bytes());
                            push_ptr(physical, &mut logical, check_ptrs, root)?;
                        }
                    }
                }
                (1u8, 0u8, entries.len())
            }
            Self::Branch { level, children } => {
                if *level == 0
                    || *level > MAX_LEVEL
                    || children.is_empty()
                    || !children.windows(2).all(|p| p[0].0 < p[1].0)
                {
                    return Err(corrupt("invalid block branch node"));
                }
                for (key, ptr) in children {
                    if check_ptrs {
                        key.encode_key(physical);
                    }
                    if let Some(logical) = logical.as_mut() {
                        key.encode_key(logical);
                    }
                    push_ptr(physical, &mut logical, check_ptrs, ptr)?;
                }
                (2u8, *level, children.len())
            }
            Self::Catalog(roots) => {
                if roots.is_empty() || !roots.windows(2).all(|p| p[0].0 < p[1].0) {
                    return Err(corrupt("invalid block catalog node"));
                }
                for (domain, ptr) in roots {
                    push_both(physical, &mut logical, check_ptrs, &domain.to_be_bytes());
                    push_ptr(physical, &mut logical, check_ptrs, ptr)?;
                }
                (4u8, 0u8, roots.len())
            }
            Self::Blob { next, data } => {
                if data.is_empty() || data.len() > BLOB_MAX {
                    return Err(corrupt("invalid block overflow blob"));
                }
                match next {
                    None => push_both(physical, &mut logical, check_ptrs, &[0]),
                    Some(ptr) => {
                        push_both(physical, &mut logical, check_ptrs, &[1]);
                        push_ptr(physical, &mut logical, check_ptrs, ptr)?;
                    }
                }
                push_both(
                    physical,
                    &mut logical,
                    check_ptrs,
                    &(data.len() as u32).to_le_bytes(),
                );
                push_both(physical, &mut logical, check_ptrs, data);
                (3u8, 0u8, 0usize)
            }
        };
        Ok((kind, level, count))
    }

    fn address_independent(&self) -> bool {
        match self {
            Self::Leaf(entries) => entries
                .iter()
                .all(|(_, v)| matches!(v, BlockValue::Inline(_))),
            Self::Blob { next, .. } => next.is_none(),
            _ => false,
        }
    }

    /// Encode this node into physical bytes plus its address-independent
    /// Merkle `logical_digest`. Address-dependent nodes are walked once.
    pub fn encode(&self, digest_alg: BlockDigestAlg) -> Result<(Vec<u8>, [u8; 32])> {
        if self.address_independent() {
            let physical = self.encode_body()?;
            let logical = digest_alg.digest(&physical);
            return Ok((physical, logical));
        }
        let mut physical = Vec::new();
        let mut logical_body = Vec::new();
        let (kind, level, count) = self.write_body(&mut physical, Some(&mut logical_body), true)?;
        let logical = digest_alg.digest(&seal_node(kind, level, count, logical_body));
        Ok((seal_node(kind, level, count, physical), logical))
    }

    pub fn decode(
        bytes: &[u8],
        digest_alg: BlockDigestAlg,
        expected_logical: [u8; 32],
    ) -> Result<Self> {
        if bytes.len() < HEADER_LEN || &bytes[..8] != NODE_MAGIC {
            return Err(corrupt("invalid metadata block node header"));
        }
        let kind = bytes[8];
        let level = bytes[9];
        let count = u16::from_le_bytes(bytes[10..12].try_into().unwrap()) as usize;
        let body_len = u32::from_le_bytes(bytes[12..16].try_into().unwrap()) as usize;
        if HEADER_LEN + body_len != bytes.len() {
            return Err(corrupt("metadata block node length mismatch"));
        }
        let mut input = &bytes[HEADER_LEN..];
        let node = match kind {
            1 if level == 0 && count > 0 => {
                let mut entries = Vec::with_capacity(count);
                for _ in 0..count {
                    let key = TypedKey::decode_key(&mut input)?;
                    let tag = read_u8(&mut input)?;
                    let value = match tag {
                        0 => {
                            let len = read_u32(&mut input)? as usize;
                            if len > INLINE_MAX {
                                return Err(corrupt("oversized inline value in block leaf"));
                            }
                            BlockValue::Inline(take(&mut input, len)?.to_vec())
                        }
                        1 => {
                            let len = read_u32(&mut input)? as usize;
                            if len <= INLINE_MAX || len > MAX_VALUE {
                                return Err(corrupt("invalid blob length in block leaf"));
                            }
                            let first = BlockPtr::decode(&mut input)?;
                            BlockValue::Blob { len, first }
                        }
                        2 => {
                            let txid = read_u64(&mut input)?;
                            let root = BlockPtr::decode(&mut input)?;
                            BlockValue::Snapshot { txid, root }
                        }
                        _ => return Err(corrupt("unknown block value tag")),
                    };
                    entries.push((key, value));
                }
                Self::Leaf(entries)
            }
            2 if level > 0 && level <= MAX_LEVEL && count > 0 => {
                let mut children = Vec::with_capacity(count);
                for _ in 0..count {
                    let key = TypedKey::decode_key(&mut input)?;
                    let ptr = BlockPtr::decode(&mut input)?;
                    children.push((key, ptr));
                }
                Self::Branch { level, children }
            }
            3 if level == 0 && count == 0 => {
                let has_next = read_u8(&mut input)?;
                let next = match has_next {
                    0 => None,
                    1 => Some(BlockPtr::decode(&mut input)?),
                    _ => return Err(corrupt("invalid blob next tag")),
                };
                let len = read_u32(&mut input)? as usize;
                if len == 0 || len > BLOB_MAX {
                    return Err(corrupt("invalid blob data length"));
                }
                let data = take(&mut input, len)?.to_vec();
                Self::Blob { next, data }
            }
            4 if level == 0 && count > 0 => {
                let mut roots = Vec::with_capacity(count);
                for _ in 0..count {
                    let domain = u16::from_be_bytes(take(&mut input, 2)?.try_into().unwrap());
                    let ptr = BlockPtr::decode(&mut input)?;
                    roots.push((domain, ptr));
                }
                Self::Catalog(roots)
            }
            _ => return Err(corrupt("unknown or malformed metadata block node kind")),
        };
        if !input.is_empty() {
            return Err(corrupt("trailing bytes in metadata block node"));
        }
        let logical = if node.address_independent() {
            // Re-encode to reject unsorted keys and out-of-range values.
            let canonical = node.encode_body()?;
            if canonical != bytes {
                return Err(corrupt("non-canonical address-independent block node"));
            }
            digest_alg.digest(&canonical)
        } else {
            let mut scratch = Vec::new();
            let mut logical_body = Vec::new();
            let (kind, level, count) =
                node.write_body(&mut scratch, Some(&mut logical_body), false)?;
            digest_alg.digest(&seal_node(kind, level, count, logical_body))
        };
        if logical != expected_logical {
            return Err(ArgosError::Checksum(
                "metadata block node Merkle digest mismatch".into(),
            ));
        }
        Ok(node)
    }
}

fn take<'a>(input: &mut &'a [u8], len: usize) -> Result<&'a [u8]> {
    let (head, tail) = input
        .split_at_checked(len)
        .ok_or_else(|| corrupt("truncated metadata block node"))?;
    *input = tail;
    Ok(head)
}

fn read_u8(input: &mut &[u8]) -> Result<u8> {
    Ok(take(input, 1)?[0])
}

fn read_u32(input: &mut &[u8]) -> Result<u32> {
    Ok(u32::from_le_bytes(take(input, 4)?.try_into().unwrap()))
}

fn read_u64(input: &mut &[u8]) -> Result<u64> {
    Ok(u64::from_le_bytes(take(input, 8)?.try_into().unwrap()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::raw::paged_metadata::block_tree::ptr::ShardPtr;
    use crate::types::Compression;

    fn sample_ptr(id: u64, offset: u64, logical_digest: [u8; 32]) -> BlockPtr {
        BlockPtr {
            block_id: id,
            birth_txid: 1,
            k: 2,
            m: 1,
            logical_size: 128,
            physical_size: 128,
            shard_size: 64,
            compression: Compression::None,
            digest_alg: BlockDigestAlg::Blake3,
            key_epoch: 0,
            nonce: Vec::new(),
            payload_digest: [id as u8; 32],
            logical_digest,
            shards: (0..3)
                .map(|slot| ShardPtr {
                    slot,
                    disk_id: format!("disk-{slot:04}"),
                    offset,
                    length: 4096,
                    digest: [slot as u8; 32],
                })
                .collect(),
        }
    }

    #[test]
    fn branch_logical_digest_is_address_independent() {
        let k1 = TypedKey::new(17, b"a").unwrap();
        let k2 = TypedKey::new(17, b"b").unwrap();
        let n1 = BlockNode::Branch {
            level: 1,
            children: vec![
                (k1.clone(), sample_ptr(1, 4096, [0xaa; 32])),
                (k2.clone(), sample_ptr(2, 8192, [0xbb; 32])),
            ],
        };
        // Same logical children relocated to totally different physical offsets & IDs.
        let n2 = BlockNode::Branch {
            level: 1,
            children: vec![
                (k1, sample_ptr(99, 65536, [0xaa; 32])),
                (k2, sample_ptr(100, 131072, [0xbb; 32])),
            ],
        };
        let (b1, l1) = n1.encode(BlockDigestAlg::Blake3).unwrap();
        let (b2, l2) = n2.encode(BlockDigestAlg::Blake3).unwrap();
        assert_ne!(b1, b2);
        assert_eq!(l1, l2);
        assert_eq!(
            BlockNode::decode(&b1, BlockDigestAlg::Blake3, l1).unwrap(),
            n1
        );
        assert_eq!(
            BlockNode::decode(&b2, BlockDigestAlg::Blake3, l2).unwrap(),
            n2
        );
    }
}
