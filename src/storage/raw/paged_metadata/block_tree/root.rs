//! Small replicated certified root ring for ZFS-style `BlockTree` pools.
//!
//! Only the root `BlockPtr` and certified quorum control records are replicated
//! across members (256 KiB fixed per member). All bulk metadata lives as
//! erasure-coded blocks in the shared `DataRegion`.
use super::ptr::BlockPtr;
use crate::backend::StorageBackend;
use crate::error::{ArgosError, Result};
use crate::storage::raw::paged_metadata::wire::{Hash, MetadataFeatures};
use crate::storage::raw::paged_metadata::Arena;
use std::collections::{BTreeMap, BTreeSet};

pub(crate) const ROOT_RING_BYTES: u64 = 256 * 1024;
const ROOT_SLOT_BYTES: usize = 64 * 1024;
const CERT_SLOT_BYTES: usize = 4096;
const ROOT_MAGIC: &[u8; 8] = b"ARGRT004";
const CERT_MAGIC: &[u8; 8] = b"ARGCT004";
const ROOT_VERSION: u16 = 1;

fn corrupt(message: impl Into<String>) -> ArgosError {
    ArgosError::CorruptedMetadata(message.into())
}

pub fn pool_namespace(pool: [u8; 16]) -> Hash {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"ArgosFS/block-tree/namespace/v1\0");
    hasher.update(&pool);
    *hasher.finalize().as_bytes()
}

pub fn compute_logical_hash(features: MetadataFeatures, tree: Option<&BlockPtr>) -> Hash {
    let tree_hash = tree.map_or([0u8; 32], |p| p.logical_digest);
    let mut bytes = b"ArgosFS/logical-root/v3\0".to_vec();
    bytes.extend_from_slice(&features.compat.to_le_bytes());
    bytes.extend_from_slice(&features.ro_compat.to_le_bytes());
    bytes.extend_from_slice(&features.incompat.to_le_bytes());
    bytes.extend_from_slice(&tree_hash);
    crate::util::digest(&bytes)
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BlockRoot {
    pub epoch: u64,
    pub txid: u64,
    pub next_block_id: u64,
    pub features: MetadataFeatures,
    pub tree: Option<BlockPtr>,
    pub logical_hash: Hash,
}

impl BlockRoot {
    pub fn empty(epoch: u64) -> Self {
        let features = MetadataFeatures::default();
        let logical_hash = compute_logical_hash(features, None);
        Self {
            epoch,
            txid: 0,
            next_block_id: 1,
            features,
            tree: None,
            logical_hash,
        }
    }

    pub fn identity(&self) -> (u64, Hash) {
        (self.txid, self.logical_hash)
    }

    pub fn validate_features(&self, writable: bool) -> Result<()> {
        self.features.validate(writable)
    }

    pub fn encode(&self, namespace: Hash) -> Result<Vec<u8>> {
        let mut ptr_bytes = Vec::new();
        if let Some(tree) = &self.tree {
            tree.validate()?;
            tree.encode(&mut ptr_bytes);
        }
        // Header: magic(8) + version(2) + reserved(6) + namespace(32) + epoch(8)
        // + txid(8) + next_block_id(8) + features(24) + logical_hash(32)
        // + has_tree(1) + pad(3) + ptr_len(4) = 136 bytes.
        let header_len = 136;
        if header_len + ptr_bytes.len() + 32 > ROOT_SLOT_BYTES {
            return Err(corrupt("block tree root exceeds root ring slot capacity"));
        }
        let mut out = vec![0u8; ROOT_SLOT_BYTES];
        out[0..8].copy_from_slice(ROOT_MAGIC);
        out[8..10].copy_from_slice(&ROOT_VERSION.to_le_bytes());
        out[16..48].copy_from_slice(&namespace);
        out[48..56].copy_from_slice(&self.epoch.to_le_bytes());
        out[56..64].copy_from_slice(&self.txid.to_le_bytes());
        out[64..72].copy_from_slice(&self.next_block_id.to_le_bytes());
        out[72..80].copy_from_slice(&self.features.compat.to_le_bytes());
        out[80..88].copy_from_slice(&self.features.ro_compat.to_le_bytes());
        out[88..96].copy_from_slice(&self.features.incompat.to_le_bytes());
        out[96..128].copy_from_slice(&self.logical_hash);
        out[128] = u8::from(self.tree.is_some());
        out[132..136].copy_from_slice(&(ptr_bytes.len() as u32).to_le_bytes());
        out[header_len..header_len + ptr_bytes.len()].copy_from_slice(&ptr_bytes);
        let checksum = crate::util::digest(&out[..ROOT_SLOT_BYTES - 32]);
        out[ROOT_SLOT_BYTES - 32..].copy_from_slice(&checksum);
        Ok(out)
    }

    pub fn decode(bytes: &[u8], namespace: Hash) -> Result<Option<Self>> {
        if bytes.len() != ROOT_SLOT_BYTES {
            return Err(corrupt("invalid block tree root slot length"));
        }
        if bytes.iter().all(|&b| b == 0) {
            return Ok(None);
        }
        if &bytes[0..8] != ROOT_MAGIC || bytes[16..48] != namespace[..] {
            return Err(ArgosError::Checksum(
                "block tree root magic or namespace mismatch".into(),
            ));
        }
        let checksum = crate::util::digest(&bytes[..ROOT_SLOT_BYTES - 32]);
        if checksum[..] != bytes[ROOT_SLOT_BYTES - 32..] {
            return Err(ArgosError::Checksum(
                "block tree root checksum mismatch".into(),
            ));
        }
        let version = u16::from_le_bytes(bytes[8..10].try_into().unwrap());
        if version != ROOT_VERSION {
            return Err(ArgosError::IncompatibleFormat(format!(
                "unsupported block tree root version {version}"
            )));
        }
        if bytes[10..16].iter().any(|&b| b != 0) || bytes[129..132].iter().any(|&b| b != 0) {
            return Err(corrupt("non-zero reserved bytes in block tree root"));
        }
        let epoch = u64::from_le_bytes(bytes[48..56].try_into().unwrap());
        let txid = u64::from_le_bytes(bytes[56..64].try_into().unwrap());
        let next_block_id = u64::from_le_bytes(bytes[64..72].try_into().unwrap());
        let features = MetadataFeatures {
            compat: u64::from_le_bytes(bytes[72..80].try_into().unwrap()),
            ro_compat: u64::from_le_bytes(bytes[80..88].try_into().unwrap()),
            incompat: u64::from_le_bytes(bytes[88..96].try_into().unwrap()),
        };
        let logical_hash: Hash = bytes[96..128].try_into().unwrap();
        let has_tree = bytes[128];
        let ptr_len = u32::from_le_bytes(bytes[132..136].try_into().unwrap()) as usize;
        let header_len = 136;
        if header_len + ptr_len > ROOT_SLOT_BYTES - 32
            || bytes[header_len + ptr_len..ROOT_SLOT_BYTES - 32]
                .iter()
                .any(|&b| b != 0)
        {
            return Err(corrupt("invalid block tree root pointer bounds or padding"));
        }
        let tree = match has_tree {
            0 if ptr_len == 0 => None,
            1 if ptr_len > 0 => {
                let mut slice = &bytes[header_len..header_len + ptr_len];
                let ptr = BlockPtr::decode(&mut slice)?;
                if !slice.is_empty() {
                    return Err(corrupt("trailing bytes after block tree root pointer"));
                }
                Some(ptr)
            }
            _ => return Err(corrupt("inconsistent block tree root pointer presence")),
        };
        if next_block_id == 0 || compute_logical_hash(features, tree.as_ref()) != logical_hash {
            return Err(corrupt("block tree root logical hash mismatch"));
        }
        Ok(Some(Self {
            epoch,
            txid,
            next_block_id,
            features,
            tree,
            logical_hash,
        }))
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BlockCert {
    pub epoch: u64,
    pub txid: u64,
    pub logical_hash: Hash,
}

impl BlockCert {
    pub fn encode(self, namespace: Hash) -> [u8; CERT_SLOT_BYTES] {
        let mut out = [0u8; CERT_SLOT_BYTES];
        out[0..8].copy_from_slice(CERT_MAGIC);
        out[8..10].copy_from_slice(&ROOT_VERSION.to_le_bytes());
        out[16..48].copy_from_slice(&namespace);
        out[48..56].copy_from_slice(&self.epoch.to_le_bytes());
        out[56..64].copy_from_slice(&self.txid.to_le_bytes());
        out[64..96].copy_from_slice(&self.logical_hash);
        let checksum = crate::util::digest(&out[..CERT_SLOT_BYTES - 32]);
        out[CERT_SLOT_BYTES - 32..].copy_from_slice(&checksum);
        out
    }

    pub fn decode(bytes: &[u8], namespace: Hash) -> Result<Option<Self>> {
        if bytes.len() != CERT_SLOT_BYTES {
            return Err(corrupt("invalid block tree certificate length"));
        }
        if bytes.iter().all(|&b| b == 0) {
            return Ok(None);
        }
        if &bytes[0..8] != CERT_MAGIC || bytes[16..48] != namespace[..] {
            return Err(ArgosError::Checksum(
                "block tree certificate magic or namespace mismatch".into(),
            ));
        }
        let checksum = crate::util::digest(&bytes[..CERT_SLOT_BYTES - 32]);
        if checksum[..] != bytes[CERT_SLOT_BYTES - 32..] {
            return Err(ArgosError::Checksum(
                "block tree certificate checksum mismatch".into(),
            ));
        }
        let version = u16::from_le_bytes(bytes[8..10].try_into().unwrap());
        if version != ROOT_VERSION {
            return Err(ArgosError::IncompatibleFormat(format!(
                "unsupported block tree certificate version {version}"
            )));
        }
        if bytes[10..16].iter().any(|&b| b != 0)
            || bytes[96..CERT_SLOT_BYTES - 32].iter().any(|&b| b != 0)
        {
            return Err(corrupt("non-zero padding in block tree certificate"));
        }
        Ok(Some(Self {
            epoch: u64::from_le_bytes(bytes[48..56].try_into().unwrap()),
            txid: u64::from_le_bytes(bytes[56..64].try_into().unwrap()),
            logical_hash: bytes[64..96].try_into().unwrap(),
        }))
    }
}

#[derive(Clone, Debug)]
pub struct RootMember {
    pub arena: Arena,
    pub roots: [Option<BlockRoot>; 2],
    pub certs: [Option<BlockCert>; 2],
    pub headers_complete: bool,
}

impl RootMember {
    fn root_offset(&self, slot: usize) -> u64 {
        self.arena.offset + (slot as u64) * (ROOT_SLOT_BYTES as u64)
    }

    fn cert_offset(&self, slot: usize) -> u64 {
        self.arena.offset + ((2 + slot) as u64) * (ROOT_SLOT_BYTES as u64)
    }

    pub fn validate_arena(&self) -> Result<()> {
        if !self.arena.offset.is_multiple_of(4096) || self.arena.length < ROOT_RING_BYTES {
            return Err(ArgosError::Invalid(format!(
                "block tree root ring too small on {}",
                self.arena.disk_id
            )));
        }
        Ok(())
    }

    pub fn format(
        backend: &dyn StorageBackend,
        arena: Arena,
        namespace: Hash,
        initial_root: &BlockRoot,
    ) -> Result<Self> {
        let mut member = Self {
            arena,
            roots: [None, None],
            certs: [None, None],
            headers_complete: true,
        };
        member.validate_arena()?;
        // Zero all 4 slots so stale data from previous uses cannot be read.
        let zero = vec![0u8; ROOT_RING_BYTES as usize];
        backend.write_at(&member.arena.disk_id, member.arena.offset, &zero)?;
        let root_bytes = initial_root.encode(namespace)?;
        let cert = BlockCert {
            epoch: initial_root.epoch,
            txid: initial_root.txid,
            logical_hash: initial_root.logical_hash,
        };
        let cert_bytes = cert.encode(namespace);
        backend.write_at(&member.arena.disk_id, member.root_offset(0), &root_bytes)?;
        backend.write_at(&member.arena.disk_id, member.cert_offset(0), &cert_bytes)?;
        backend.flush_device(&member.arena.disk_id)?;
        member.roots[0] = Some(initial_root.clone());
        member.certs[0] = Some(cert);
        Ok(member)
    }

    /// A present member whose root ring could not be read.
    ///
    /// The member is still configured in the authenticated epoch, so it must
    /// stay in `BlockTree::members`: `confirm_all` can then rewrite the
    /// current root/certificate on the next barrier (or report a
    /// device-specific failure) instead of silently shrinking the writable
    /// member set.
    pub fn unreadable(arena: Arena) -> Result<Self> {
        let member = Self {
            arena,
            roots: [None, None],
            certs: [None, None],
            headers_complete: false,
        };
        member.validate_arena()?;
        Ok(member)
    }

    pub fn open(
        backend: &dyn StorageBackend,
        arena: Arena,
        namespace: Hash,
        max_epoch: u64,
    ) -> Result<Self> {
        let mut member = Self {
            arena,
            roots: [None, None],
            certs: [None, None],
            headers_complete: true,
        };
        member.validate_arena()?;
        for slot in 0..2 {
            let mut rbuf = vec![0u8; ROOT_SLOT_BYTES];
            match backend.read_at(&member.arena.disk_id, member.root_offset(slot), &mut rbuf) {
                Ok(()) => match BlockRoot::decode(&rbuf, namespace) {
                    Ok(Some(root)) if root.epoch <= max_epoch => member.roots[slot] = Some(root),
                    Ok(Some(_)) => {} // Uncommitted future topology root: ignore safely.
                    Ok(None) => {}
                    Err(err @ ArgosError::IncompatibleFormat(_)) => return Err(err),
                    Err(_) => member.headers_complete = false,
                },
                Err(err) if err.is_fatal_device_error() => return Err(err),
                Err(_) => member.headers_complete = false,
            }
            let mut cbuf = vec![0u8; CERT_SLOT_BYTES];
            match backend.read_at(&member.arena.disk_id, member.cert_offset(slot), &mut cbuf) {
                Ok(()) => match BlockCert::decode(&cbuf, namespace) {
                    Ok(Some(cert)) if cert.epoch <= max_epoch => member.certs[slot] = Some(cert),
                    Ok(Some(_)) => {}
                    Ok(None) => {}
                    Err(err @ ArgosError::IncompatibleFormat(_)) => return Err(err),
                    Err(_) => member.headers_complete = false,
                },
                Err(err) if err.is_fatal_device_error() => return Err(err),
                Err(_) => member.headers_complete = false,
            }
        }
        Ok(member)
    }

    pub fn root_slot(&self, identity: (u64, Hash)) -> Option<usize> {
        (0..2)
            .filter(|&slot| {
                self.roots[slot]
                    .as_ref()
                    .is_some_and(|r| r.identity() == identity)
            })
            .max_by_key(|&slot| self.is_certified(slot))
    }

    pub fn is_certified(&self, slot: usize) -> bool {
        let Some(root) = &self.roots[slot] else {
            return false;
        };
        self.certs[slot].is_some_and(|c| {
            c.epoch == root.epoch && c.txid == root.txid && c.logical_hash == root.logical_hash
        })
    }

    pub fn write_root(
        &mut self,
        backend: &dyn StorageBackend,
        namespace: Hash,
        slot: usize,
        root: BlockRoot,
    ) -> Result<()> {
        let bytes = root.encode(namespace)?;
        backend.write_at(&self.arena.disk_id, self.root_offset(slot), &bytes)?;
        backend.flush_device(&self.arena.disk_id)?;
        self.roots[slot] = Some(root);
        if !self.is_certified(slot) {
            self.certs[slot] = None;
        }
        Ok(())
    }

    pub fn write_cert(
        &mut self,
        backend: &dyn StorageBackend,
        namespace: Hash,
        slot: usize,
        cert: BlockCert,
    ) -> Result<()> {
        let bytes = cert.encode(namespace);
        backend.write_at(&self.arena.disk_id, self.cert_offset(slot), &bytes)?;
        backend.flush_device(&self.arena.disk_id)?;
        self.certs[slot] = Some(cert);
        Ok(())
    }

    /// Choose which slot to overwrite next so the currently active root slot is
    /// always preserved as the alternate recovery root.
    pub fn next_slot(&self, current_identity: (u64, Hash)) -> usize {
        match self.root_slot(current_identity) {
            Some(keep) => 1 - keep,
            None => {
                // Keep whichever slot currently holds the newest root.
                let keep = (0..2)
                    .filter(|&s| self.roots[s].is_some())
                    .max_by_key(|&s| {
                        let r = self.roots[s].as_ref().unwrap();
                        (self.is_certified(s), r.txid)
                    })
                    .unwrap_or(1);
                1 - keep
            }
        }
    }
}

/// Elect the highest certified root from the opened root-ring members.
pub fn elect_root(members: &[RootMember], configured_members: usize) -> Result<BlockRoot> {
    let quorum = configured_members / 2 + 1;
    let valid_members = members
        .iter()
        .filter(|m| m.roots.iter().any(Option::is_some))
        .count();
    if valid_members < quorum {
        return Err(ArgosError::QuorumUnavailable {
            operation: "block tree metadata".into(),
            need: quorum,
            have: valid_members,
        });
    }
    let mut votes: BTreeMap<(u64, Hash), usize> = BTreeMap::new();
    let mut candidates: BTreeMap<(u64, Hash), BlockRoot> = BTreeMap::new();
    let mut certified: BTreeSet<(u64, Hash)> = BTreeSet::new();

    for member in members {
        let mut seen = BTreeSet::new();
        for root in member.roots.iter().flatten() {
            let id = root.identity();
            if seen.insert(id) {
                *votes.entry(id).or_default() += 1;
            }
            if let Some(existing) = candidates.get(&id) {
                if existing != root {
                    return Err(corrupt(
                        "divergent block tree roots for identical txid and hash",
                    ));
                }
            } else {
                candidates.insert(id, root.clone());
            }
        }
        for cert in member.certs.iter().flatten() {
            certified.insert((cert.txid, cert.logical_hash));
        }
    }

    let highest_cert_txid = certified.iter().map(|(txid, _)| *txid).max();

    // Choose the highest txid that has either a quorum of root votes OR a
    // durable certificate with a matching readable root.
    let mut elected: Vec<BlockRoot> = candidates
        .into_iter()
        .filter(|(id, _)| votes.get(id).copied().unwrap_or(0) >= quorum || certified.contains(id))
        .map(|(_, root)| root)
        .collect();
    elected.sort_by_key(|r| (r.txid, r.epoch));
    let Some(chosen) = elected.pop() else {
        return Err(ArgosError::QuorumUnavailable {
            operation: "block tree root election".into(),
            need: quorum,
            have: valid_members,
        });
    };
    if let Some(max_cert) = highest_cert_txid {
        if max_cert > chosen.txid {
            return Err(corrupt(
                "cannot roll back behind a certified block tree root",
            ));
        }
    }
    Ok(chosen)
}
