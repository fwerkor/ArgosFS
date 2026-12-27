//! Self-describing erasure-coded block pointers and unified block codec.
//!
//! Every metadata block in a ZFS-style `BlockTree` is addressed by a `BlockPtr`
//! carrying its own `(k, m, shards)` layout, birth transaction ID, compression,
//! checksum algorithm, optional encryption key epoch, and Merkle digests.
//! Different blocks in the same tree may use different erasure layouts, so
//! topology changes never require rewriting existing metadata.
use crate::backend::StorageBackend;
use crate::data::crypto;
use crate::data::erasure::RsCodec;
use crate::error::{ArgosError, Result};
use crate::types::{Compression, PhysicalExtent};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

pub(crate) const MAX_SHARDS: usize = 256;
pub(crate) const MAX_BLOCK_PAYLOAD: usize = 64 * 1024 * 1024;
pub(crate) const EXTENT_ALIGN: u64 = 4096;
const PTR_VERSION: u8 = 1;

fn corrupt(message: impl Into<String>) -> ArgosError {
    ArgosError::CorruptedMetadata(message.into())
}

fn invalid(message: impl Into<String>) -> ArgosError {
    ArgosError::Invalid(message.into())
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub enum BlockDigestAlg {
    #[default]
    Blake3 = 0,
    #[cfg(feature = "sha256-checksums")]
    Sha256 = 1,
}

impl BlockDigestAlg {
    pub fn from_wire(tag: u8) -> Result<Self> {
        match tag {
            0 => Ok(Self::Blake3),
            #[cfg(feature = "sha256-checksums")]
            1 => Ok(Self::Sha256),
            _ => Err(ArgosError::IncompatibleFormat(format!(
                "unsupported block pointer digest algorithm {tag}"
            ))),
        }
    }

    pub fn to_wire(self) -> u8 {
        match self {
            Self::Blake3 => 0,
            #[cfg(feature = "sha256-checksums")]
            Self::Sha256 => 1,
        }
    }

    pub fn digest(self, bytes: &[u8]) -> [u8; 32] {
        match self {
            Self::Blake3 => crate::util::digest(bytes),
            #[cfg(feature = "sha256-checksums")]
            Self::Sha256 => {
                use sha2::Digest;
                sha2::Sha256::digest(bytes).into()
            }
        }
    }
}

fn compression_to_wire(c: Compression) -> u8 {
    match c {
        Compression::None => 0,
        Compression::Lz4 => 1,
        Compression::Zstd => 2,
    }
}

fn compression_from_wire(tag: u8) -> Result<Compression> {
    match tag {
        0 => Ok(Compression::None),
        1 => Ok(Compression::Lz4),
        2 => Ok(Compression::Zstd),
        _ => Err(ArgosError::IncompatibleFormat(format!(
            "unsupported block pointer compression {tag}"
        ))),
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ShardPtr {
    pub slot: u16,
    pub disk_id: String,
    pub offset: u64,
    pub length: u64,
    pub digest: [u8; 32],
}

impl ShardPtr {
    pub fn as_extent(&self, generation: u64) -> PhysicalExtent {
        PhysicalExtent {
            disk_id: self.disk_id.clone(),
            offset: self.offset,
            length: self.length,
            generation,
            flags: 0,
        }
    }

    pub fn encoded_len(&self) -> usize {
        2 + 2 + self.disk_id.len() + 8 + 8 + 32
    }

    pub fn encode(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.slot.to_le_bytes());
        out.extend_from_slice(&(self.disk_id.len() as u16).to_le_bytes());
        out.extend_from_slice(self.disk_id.as_bytes());
        out.extend_from_slice(&self.offset.to_le_bytes());
        out.extend_from_slice(&self.length.to_le_bytes());
        out.extend_from_slice(&self.digest);
    }

    pub fn decode(input: &mut &[u8]) -> Result<Self> {
        let slot = read_u16(input)?;
        let id_len = read_u16(input)? as usize;
        if id_len == 0 || id_len > 128 {
            return Err(corrupt("invalid shard pointer disk id length"));
        }
        let disk_id = std::str::from_utf8(take(input, id_len)?)
            .map_err(|_| corrupt("invalid shard pointer disk id"))?
            .to_owned();
        let offset = read_u64(input)?;
        let length = read_u64(input)?;
        let digest: [u8; 32] = take(input, 32)?.try_into().unwrap();
        Ok(Self {
            slot,
            disk_id,
            offset,
            length,
            digest,
        })
    }
}

/// First-class ZFS-style erasure-coded block pointer.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct BlockPtr {
    /// Monotonic pool-wide metadata block identifier (unique per allocation).
    pub block_id: u64,
    /// Transaction ID that birthed this immutable block (enables ZFS deadlists).
    pub birth_txid: u64,
    /// Erasure coding data shard count for this specific block.
    pub k: u16,
    /// Erasure coding parity shard count for this specific block.
    pub m: u16,
    /// Uncompressed logical payload length in bytes.
    pub logical_size: u32,
    /// Compressed (and, if encrypted, ciphertext + tag) byte length before RS padding.
    pub physical_size: u32,
    /// Exact byte length of each Reed-Solomon shard (<= every shard's extent length).
    pub shard_size: u32,
    /// Compression codec applied before optional encryption and RS encoding.
    pub compression: Compression,
    /// Checksum algorithm covering `payload_digest`, `logical_digest`, and shard digests.
    pub digest_alg: BlockDigestAlg,
    /// Encryption key epoch (0 = plaintext; >0 = AEAD encrypted under epoch N).
    pub key_epoch: u64,
    /// 24-byte XChaCha20-Poly1305 nonce when `key_epoch > 0` (empty when plaintext).
    pub nonce: Vec<u8>,
    /// Digest of the exact uncompressed bytes stored in this block (binds child BlockPtrs).
    pub payload_digest: [u8; 32],
    /// Address-independent Merkle hash of the logical node content and child logical digests.
    pub logical_digest: [u8; 32],
    /// Physical shard extents across pool members (length == k + m).
    pub shards: Vec<ShardPtr>,
}

impl BlockPtr {
    pub fn validate(&self) -> Result<()> {
        let k = usize::from(self.k);
        let m = usize::from(self.m);
        let total = k
            .checked_add(m)
            .filter(|&n| k > 0 && n <= MAX_SHARDS)
            .ok_or_else(|| corrupt("invalid block pointer k/m geometry"))?;
        if self.block_id == 0
            || self.birth_txid == 0
            || self.logical_size == 0
            || self.logical_size as usize > MAX_BLOCK_PAYLOAD
            || self.physical_size == 0
            || self.shard_size == 0
            || (self.physical_size as u64) > (self.shard_size as u64) * (k as u64)
            || self.shards.len() != total
        {
            return Err(corrupt("invalid block pointer sizing or shard count"));
        }
        if self.key_epoch == 0 {
            if !self.nonce.is_empty() {
                return Err(corrupt("plaintext block pointer carries nonce"));
            }
        } else if self.nonce.len() != crypto::NONCE_LEN || self.physical_size <= 16 {
            return Err(corrupt("encrypted block pointer has invalid nonce or size"));
        }
        let mut seen = Vec::with_capacity(self.shards.len());
        for (index, shard) in self.shards.iter().enumerate() {
            if usize::from(shard.slot) != index
                || shard.disk_id.is_empty()
                || seen.contains(&shard.disk_id.as_str())
                || shard.length == 0
                || !shard.offset.is_multiple_of(EXTENT_ALIGN)
                || !shard.length.is_multiple_of(EXTENT_ALIGN)
                || shard.length < u64::from(self.shard_size)
                || shard.offset.checked_add(shard.length).is_none()
            {
                return Err(corrupt("invalid shard extent inside block pointer"));
            }
            seen.push(shard.disk_id.as_str());
        }
        Ok(())
    }

    pub fn encoded_len(&self) -> usize {
        // version(1) + block_id(8) + birth_txid(8) + k(2) + m(2)
        // + logical(4) + physical(4) + shard_size(4) + comp(1) + digest(1)
        // + key_epoch(8) + nonce_len(1) + nonce + payload_digest(32)
        // + logical_digest(32) + shard_count(2) + shards
        1 + 8
            + 8
            + 2
            + 2
            + 4
            + 4
            + 4
            + 1
            + 1
            + 8
            + 1
            + self.nonce.len()
            + 32
            + 32
            + 2
            + self.shards.iter().map(ShardPtr::encoded_len).sum::<usize>()
    }

    pub fn encode(&self, out: &mut Vec<u8>) {
        out.push(PTR_VERSION);
        out.extend_from_slice(&self.block_id.to_le_bytes());
        out.extend_from_slice(&self.birth_txid.to_le_bytes());
        out.extend_from_slice(&self.k.to_le_bytes());
        out.extend_from_slice(&self.m.to_le_bytes());
        out.extend_from_slice(&self.logical_size.to_le_bytes());
        out.extend_from_slice(&self.physical_size.to_le_bytes());
        out.extend_from_slice(&self.shard_size.to_le_bytes());
        out.push(compression_to_wire(self.compression));
        out.push(self.digest_alg.to_wire());
        out.extend_from_slice(&self.key_epoch.to_le_bytes());
        out.push(self.nonce.len() as u8);
        out.extend_from_slice(&self.nonce);
        out.extend_from_slice(&self.payload_digest);
        out.extend_from_slice(&self.logical_digest);
        out.extend_from_slice(&(self.shards.len() as u16).to_le_bytes());
        for shard in &self.shards {
            shard.encode(out);
        }
    }

    pub fn decode(input: &mut &[u8]) -> Result<Self> {
        let version = read_u8(input)?;
        if version != PTR_VERSION {
            return Err(ArgosError::IncompatibleFormat(format!(
                "unsupported block pointer version {version}"
            )));
        }
        let block_id = read_u64(input)?;
        let birth_txid = read_u64(input)?;
        let k = read_u16(input)?;
        let m = read_u16(input)?;
        let logical_size = read_u32(input)?;
        let physical_size = read_u32(input)?;
        let shard_size = read_u32(input)?;
        let compression = compression_from_wire(read_u8(input)?)?;
        let digest_alg = BlockDigestAlg::from_wire(read_u8(input)?)?;
        let key_epoch = read_u64(input)?;
        let nonce_len = read_u8(input)? as usize;
        if nonce_len > 64 {
            return Err(corrupt("oversized block pointer nonce"));
        }
        let nonce = take(input, nonce_len)?.to_vec();
        let payload_digest: [u8; 32] = take(input, 32)?.try_into().unwrap();
        let logical_digest: [u8; 32] = take(input, 32)?.try_into().unwrap();
        let count = read_u16(input)? as usize;
        if count == 0 || count > MAX_SHARDS {
            return Err(corrupt("invalid block pointer shard count"));
        }
        let mut shards = Vec::with_capacity(count);
        for _ in 0..count {
            shards.push(ShardPtr::decode(input)?);
        }
        let ptr = Self {
            block_id,
            birth_txid,
            k,
            m,
            logical_size,
            physical_size,
            shard_size,
            compression,
            digest_alg,
            key_epoch,
            nonce,
            payload_digest,
            logical_digest,
            shards,
        };
        ptr.validate()?;
        Ok(ptr)
    }

    pub fn uses_disk(&self, disk_id: &str) -> bool {
        self.shards.iter().any(|s| s.disk_id == disk_id)
    }

    pub fn shard_for_disk(&self, disk_id: &str) -> Option<&ShardPtr> {
        self.shards.iter().find(|s| s.disk_id == disk_id)
    }

    /// Physical extent length required on each member for this block's shard.
    pub fn aligned_shard_extent_len(&self) -> u64 {
        align_up(u64::from(self.shard_size), EXTENT_ALIGN)
    }
}

/// Write policy used when allocating new COW metadata blocks.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BlockWriteLayout {
    pub k: usize,
    pub m: usize,
    pub devices: Vec<String>,
    pub compression: Compression,
    pub compression_level: i32,
    pub digest_alg: BlockDigestAlg,
    pub key_epoch: u64,
    pub key: Option<[u8; 32]>,
}

impl BlockWriteLayout {
    pub fn validate(&self) -> Result<()> {
        let total = self
            .k
            .checked_add(self.m)
            .filter(|&n| self.k > 0 && n <= MAX_SHARDS)
            .ok_or_else(|| invalid("invalid block write layout k/m"))?;
        if self.devices.len() != total
            || self.devices.iter().collect::<BTreeSet<_>>().len() != total
        {
            return Err(invalid(
                "block write layout must specify distinct devices matching k+m",
            ));
        }
        if (self.key_epoch == 0) != self.key.is_none() {
            return Err(invalid("block write layout key epoch mismatch"));
        }
        Ok(())
    }

    pub fn from_object_layout(
        layout: &super::super::objects::ObjectLayout,
        digest_alg: BlockDigestAlg,
    ) -> Self {
        Self {
            k: layout.data_shards,
            m: layout.parity_shards,
            devices: layout.devices.clone(),
            compression: layout.compression,
            compression_level: layout.compression_level,
            digest_alg,
            key_epoch: 0,
            key: None,
        }
    }
}

/// Encoded shard payloads ready to be placed into allocated per-member extents.
#[derive(Clone, Debug)]
pub struct EncodedBlock {
    pub block_id: u64,
    pub birth_txid: u64,
    pub k: u16,
    pub m: u16,
    pub logical_size: u32,
    pub physical_size: u32,
    pub shard_size: u32,
    pub compression: Compression,
    pub digest_alg: BlockDigestAlg,
    pub key_epoch: u64,
    pub nonce: Vec<u8>,
    pub payload_digest: [u8; 32],
    pub logical_digest: [u8; 32],
    pub devices: Vec<String>,
    pub shard_digests: Vec<[u8; 32]>,
    pub shards: Vec<Vec<u8>>,
}

impl EncodedBlock {
    pub fn extent_len(&self) -> u64 {
        align_up(u64::from(self.shard_size), EXTENT_ALIGN)
    }

    /// Attach physical shard offsets allocated from the shared allocator.
    pub fn finalize(self, extents: Vec<(String, u64, u64)>) -> Result<(BlockPtr, Vec<Vec<u8>>)> {
        if extents.len() != self.shards.len() {
            return Err(corrupt("encoded block extent count mismatch"));
        }
        let mut shard_ptrs = Vec::with_capacity(self.shards.len());
        for (slot, ((disk_id, offset, length), (expected_disk, digest))) in extents
            .into_iter()
            .zip(self.devices.into_iter().zip(self.shard_digests))
            .enumerate()
        {
            if disk_id != expected_disk {
                return Err(corrupt("encoded block extent disk mismatch"));
            }
            shard_ptrs.push(ShardPtr {
                slot: slot as u16,
                disk_id,
                offset,
                length,
                digest,
            });
        }
        let ptr = BlockPtr {
            block_id: self.block_id,
            birth_txid: self.birth_txid,
            k: self.k,
            m: self.m,
            logical_size: self.logical_size,
            physical_size: self.physical_size,
            shard_size: self.shard_size,
            compression: self.compression,
            digest_alg: self.digest_alg,
            key_epoch: self.key_epoch,
            nonce: self.nonce,
            payload_digest: self.payload_digest,
            logical_digest: self.logical_digest,
            shards: shard_ptrs,
        };
        ptr.validate()?;
        Ok((ptr, self.shards))
    }
}

fn block_aad(
    pool: &[u8; 16],
    block_id: u64,
    birth_txid: u64,
    key_epoch: u64,
    logical_size: u32,
    compression: Compression,
    payload_digest: &[u8; 32],
) -> Vec<u8> {
    let mut aad = b"ArgosFS/BlockTree/Block/v1\0".to_vec();
    aad.extend_from_slice(pool);
    aad.extend_from_slice(&block_id.to_be_bytes());
    aad.extend_from_slice(&birth_txid.to_be_bytes());
    aad.extend_from_slice(&key_epoch.to_be_bytes());
    aad.extend_from_slice(&logical_size.to_be_bytes());
    aad.push(compression_to_wire(compression));
    aad.extend_from_slice(payload_digest);
    aad
}

/// Group size for metadata shard-device rotation. Consecutive blocks share a
/// mapping so each member receives longer contiguous runs, then the next group
/// rotates data/parity roles across all configured devices.
pub(crate) const METADATA_ROTATION_GROUP_BLOCKS: u64 = 64;

/// Rotate the slot-to-device list by a deterministic group offset.
///
/// Slots keep their erasure-coding role (data first, parity after); only the
/// member that stores each slot changes. Grouping preserves contiguous
/// per-member runs for readahead while still spreading metadata reads and
/// data-vs-parity wear across every configured device. Pointers remain fully
/// self-describing.
fn rotated_devices(devices: &[String], block_id: u64) -> Vec<String> {
    let count = devices.len();
    if count <= 1 {
        return devices.to_vec();
    }
    let group = block_id / METADATA_ROTATION_GROUP_BLOCKS;
    let rotation = (group % count as u64) as usize;
    (0..count)
        .map(|slot| devices[(slot + rotation) % count].clone())
        .collect()
}

/// Compress, optionally encrypt, and erasure-code a logical metadata block.
pub fn encode_block(
    logical_bytes: &[u8],
    logical_digest: [u8; 32],
    block_id: u64,
    birth_txid: u64,
    layout: &BlockWriteLayout,
    pool: &[u8; 16],
) -> Result<EncodedBlock> {
    encode_block_mode(
        logical_bytes,
        logical_digest,
        block_id,
        birth_txid,
        layout,
        pool,
        false,
    )
}

/// Same as `encode_block`, except when `dry_run` is true (sizing pass before
/// physical extents are reserved) skip Reed-Solomon parity generation and
/// per-shard hashing while computing the exact `shard_size` and `extent_len`.
pub fn encode_block_mode(
    logical_bytes: &[u8],
    logical_digest: [u8; 32],
    block_id: u64,
    birth_txid: u64,
    layout: &BlockWriteLayout,
    pool: &[u8; 16],
    dry_run: bool,
) -> Result<EncodedBlock> {
    layout.validate()?;
    if logical_bytes.is_empty() || logical_bytes.len() > MAX_BLOCK_PAYLOAD {
        return Err(invalid("metadata block payload out of bounds"));
    }
    let payload_digest = layout.digest_alg.digest(logical_bytes);
    let logical_size = logical_bytes.len() as u32;
    let mut encoded = crate::data::compression::compress(
        logical_bytes,
        layout.compression,
        layout.compression_level,
    )?;
    let (key_epoch, nonce) = if let Some(key) = &layout.key {
        let aad = block_aad(
            pool,
            block_id,
            birth_txid,
            layout.key_epoch,
            logical_size,
            layout.compression,
            &payload_digest,
        );
        let (nonce, ciphertext) = crypto::encrypt_with_key(key, &encoded, &aad)?;
        encoded = ciphertext;
        (layout.key_epoch, nonce.to_vec())
    } else {
        (0, Vec::new())
    };
    let physical_size = u32::try_from(encoded.len())
        .map_err(|_| invalid("encoded metadata block exceeds u32 length"))?;
    let k = layout.k;
    let m = layout.m;
    let shard_size = encoded.len().div_ceil(k);
    let (shards, shard_digests) = if dry_run {
        (vec![Vec::new(); k + m], vec![[0u8; 32]; k + m])
    } else {
        let shards = if k == 1 && m == 0 {
            vec![encoded]
        } else {
            encoded.resize(shard_size * k, 0);
            let data_shards = encoded
                .chunks_exact(shard_size)
                .map(<[u8]>::to_vec)
                .collect::<Vec<_>>();
            RsCodec::new(k, m)?.encode_owned(data_shards)?
        };
        let shard_digests = shards
            .iter()
            .map(|s| layout.digest_alg.digest(s))
            .collect::<Vec<_>>();
        (shards, shard_digests)
    };
    Ok(EncodedBlock {
        block_id,
        birth_txid,
        k: k as u16,
        m: m as u16,
        logical_size,
        physical_size,
        shard_size: shard_size as u32,
        compression: layout.compression,
        digest_alg: layout.digest_alg,
        key_epoch,
        nonce,
        payload_digest,
        logical_digest,
        devices: rotated_devices(&layout.devices, block_id),
        shard_digests,
        shards,
    })
}

/// Read and checksum-verify all available shards of a `BlockPtr`.
/// When `read_all` is false, returns as soon as `k` valid shards are verified
/// (preferring data shards 0..k to avoid RS reconstruction on the happy path).
/// When `read_all` is true (used by scrub), reads and verifies every shard.
pub fn read_shards(
    backend: &dyn StorageBackend,
    ptr: &BlockPtr,
    available: Option<&BTreeSet<String>>,
    read_all: bool,
) -> Result<Vec<Option<Vec<u8>>>> {
    ptr.validate()?;
    let k = usize::from(ptr.k);
    let total = ptr.shards.len();
    let shard_size = ptr.shard_size as usize;
    let mut out: Vec<Option<Vec<u8>>> = vec![None; total];
    let read_one = |shard: &ShardPtr| -> Option<Vec<u8>> {
        if available.is_some_and(|avail| !avail.contains(&shard.disk_id)) {
            return None;
        }
        let mut buf = vec![0u8; shard_size];
        if backend
            .read_metadata_shard_at(&shard.disk_id, shard.offset, &mut buf)
            .is_ok()
            && ptr.digest_alg.digest(&buf) == shard.digest
        {
            Some(buf)
        } else {
            None
        }
    };

    if !read_all && k <= total {
        // Happy path: read data shards 0..k in parallel. If all k pass, no RS
        // reconstruction or parity I/O is needed.
        let data_results = if k == 1 {
            vec![read_one(&ptr.shards[0])]
        } else {
            std::thread::scope(|scope| {
                let handles = ptr.shards[..k]
                    .iter()
                    .map(|shard| scope.spawn(move || read_one(shard)))
                    .collect::<Vec<_>>();
                handles
                    .into_iter()
                    .map(|h| h.join().expect("block shard read panicked"))
                    .collect::<Vec<_>>()
            })
        };
        let mut good = 0usize;
        for (i, res) in data_results.into_iter().enumerate() {
            if res.is_some() {
                good += 1;
            }
            out[i] = res;
        }
        if good == k {
            return Ok(out);
        }
        // Fallback: read parity shards k..total in parallel to reconstruct.
        if total > k {
            let parity_results = if total - k == 1 {
                vec![read_one(&ptr.shards[k])]
            } else {
                std::thread::scope(|scope| {
                    let handles = ptr.shards[k..]
                        .iter()
                        .map(|shard| scope.spawn(move || read_one(shard)))
                        .collect::<Vec<_>>();
                    handles
                        .into_iter()
                        .map(|h| h.join().expect("block parity read panicked"))
                        .collect::<Vec<_>>()
                })
            };
            for (offset, res) in parity_results.into_iter().enumerate() {
                out[k + offset] = res;
            }
        }
        return Ok(out);
    }

    // Full scan (scrub / verification): read every shard in parallel.
    let results = if total == 1 {
        vec![read_one(&ptr.shards[0])]
    } else {
        std::thread::scope(|scope| {
            let handles = ptr
                .shards
                .iter()
                .map(|shard| scope.spawn(move || read_one(shard)))
                .collect::<Vec<_>>();
            handles
                .into_iter()
                .map(|h| h.join().expect("block shard read panicked"))
                .collect::<Vec<_>>()
        })
    };
    for (i, res) in results.into_iter().enumerate() {
        out[i] = res;
    }
    Ok(out)
}

/// Reconstruct all `k + m` shards from any `k` verified shards and check every
/// reconstructed shard digest.
pub fn reconstruct_all_shards(
    ptr: &BlockPtr,
    shards: Vec<Option<Vec<u8>>>,
) -> Result<Vec<Vec<u8>>> {
    ptr.validate()?;
    let k = usize::from(ptr.k);
    let m = usize::from(ptr.m);
    if shards.len() != k + m {
        return Err(corrupt("block pointer shard count mismatch"));
    }
    let recovered = if shards.iter().all(Option::is_some) {
        shards.into_iter().map(Option::unwrap).collect::<Vec<_>>()
    } else {
        RsCodec::reconstruct_cached(k, m, shards)?
    };
    for (shard, bytes) in ptr.shards.iter().zip(&recovered) {
        if bytes.len() != ptr.shard_size as usize || ptr.digest_alg.digest(bytes) != shard.digest {
            return Err(ArgosError::Checksum(format!(
                "reconstructed metadata shard {} mismatch for block {}",
                shard.slot, ptr.block_id
            )));
        }
    }
    Ok(recovered)
}

/// Decode verified shards (reconstructing from parity if needed) back to the
/// original uncompressed logical block bytes and verify `payload_digest`.
pub fn decode_block(
    ptr: &BlockPtr,
    shards: Vec<Option<Vec<u8>>>,
    keys: &BTreeMap<u64, [u8; 32]>,
    pool: &[u8; 16],
) -> Result<Vec<u8>> {
    ptr.validate()?;
    let k = usize::from(ptr.k);
    let m = usize::from(ptr.m);
    if shards.len() != k + m {
        return Err(corrupt("block pointer shard count mismatch"));
    }
    let data_shards: Vec<Vec<u8>> = if shards[..k].iter().all(Option::is_some) {
        shards.into_iter().take(k).map(Option::unwrap).collect()
    } else {
        let recovered = reconstruct_all_shards(ptr, shards)?;
        recovered.into_iter().take(k).collect()
    };
    let mut encoded = if data_shards.len() == 1 {
        data_shards.into_iter().next().unwrap()
    } else {
        let mut flat = Vec::with_capacity(k * ptr.shard_size as usize);
        for shard in data_shards {
            flat.extend_from_slice(&shard);
        }
        flat
    };
    encoded.truncate(ptr.physical_size as usize);
    if ptr.key_epoch > 0 {
        let key = keys.get(&ptr.key_epoch).ok_or_else(|| {
            ArgosError::PermissionDenied("metadata block key epoch locked".into())
        })?;
        let aad = block_aad(
            pool,
            ptr.block_id,
            ptr.birth_txid,
            ptr.key_epoch,
            ptr.logical_size,
            ptr.compression,
            &ptr.payload_digest,
        );
        encoded = crypto::decrypt_with_key(key, &ptr.nonce, &encoded, &aad)?;
    }
    let logical_size = ptr.logical_size as usize;
    let logical = match ptr.compression {
        Compression::None => encoded,
        Compression::Lz4 => {
            if encoded.len() < 4
                || u32::from_le_bytes(encoded[..4].try_into().unwrap()) as usize != logical_size
            {
                return Err(corrupt("metadata block LZ4 size mismatch"));
            }
            lz4_flex::block::decompress(&encoded[4..], logical_size)
                .map_err(|_| corrupt("metadata block LZ4 decode failed"))?
        }
        Compression::Zstd => zstd::bulk::decompress(&encoded, logical_size)
            .map_err(|_| corrupt("metadata block Zstd decode failed"))?,
    };
    if logical.len() != logical_size || ptr.digest_alg.digest(&logical) != ptr.payload_digest {
        return Err(ArgosError::Checksum(format!(
            "metadata block {} payload checksum mismatch",
            ptr.block_id
        )));
    }
    Ok(logical)
}

pub fn align_up(value: u64, align: u64) -> u64 {
    value.div_ceil(align) * align
}

fn take<'a>(input: &mut &'a [u8], len: usize) -> Result<&'a [u8]> {
    let (head, tail) = input
        .split_at_checked(len)
        .ok_or_else(|| corrupt("truncated block pointer"))?;
    *input = tail;
    Ok(head)
}

fn read_u8(input: &mut &[u8]) -> Result<u8> {
    Ok(take(input, 1)?[0])
}

fn read_u16(input: &mut &[u8]) -> Result<u16> {
    Ok(u16::from_le_bytes(take(input, 2)?.try_into().unwrap()))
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

    #[test]
    fn metadata_rotation_changes_by_group_not_every_block() {
        let payload = vec![0x33; 12_345];
        let digest = crate::util::digest(&payload);
        let layout = BlockWriteLayout {
            k: 3,
            m: 2,
            devices: (0..5).map(|i| format!("disk-{i:04}")).collect(),
            compression: Compression::Lz4,
            compression_level: 0,
            digest_alg: BlockDigestAlg::Blake3,
            key_epoch: 0,
            key: None,
        };
        let pool = [0x42u8; 16];
        let first = encode_block(&payload, digest, 0, 1, &layout, &pool).unwrap();
        let same_group = encode_block(&payload, digest, 63, 1, &layout, &pool).unwrap();
        let next_group = encode_block(&payload, digest, 64, 1, &layout, &pool).unwrap();
        assert_eq!(first.devices, layout.devices);
        assert_eq!(same_group.devices, first.devices);
        assert_ne!(next_group.devices, first.devices);
    }

    #[test]
    fn block_ptr_roundtrip_and_parity_reconstruct() {
        let pool = [0x42u8; 16];
        let payload = vec![0xab; 12_345];
        let logical_digest = crate::util::digest(&payload);
        let layout = BlockWriteLayout {
            k: 3,
            m: 2,
            devices: (0..5).map(|i| format!("disk-{i:04}")).collect(),
            compression: Compression::Lz4,
            compression_level: 0,
            digest_alg: BlockDigestAlg::Blake3,
            key_epoch: 1,
            key: Some([0x11u8; 32]),
        };
        let encoded = encode_block(&payload, logical_digest, 64 + 7, 3, &layout, &pool).unwrap();
        assert_ne!(encoded.devices, layout.devices);
        let ext_len = encoded.extent_len();
        let extents = encoded
            .devices
            .iter()
            .enumerate()
            .map(|(i, d)| (d.clone(), 4096 * (i as u64 + 1), ext_len))
            .collect();
        let (ptr, shards) = encoded.finalize(extents).unwrap();

        let mut wire = Vec::new();
        ptr.encode(&mut wire);
        assert_eq!(wire.len(), ptr.encoded_len());
        let mut slice = wire.as_slice();
        let decoded_ptr = BlockPtr::decode(&mut slice).unwrap();
        assert!(slice.is_empty());
        assert_eq!(decoded_ptr, ptr);

        // Drop 2 shards (up to m = 2) and reconstruct from parity + decrypt + decompress.
        let mut partial: Vec<Option<Vec<u8>>> = shards.into_iter().map(Some).collect();
        partial[0] = None;
        partial[2] = None;
        let keys = BTreeMap::from([(1u64, [0x11u8; 32])]);
        let recovered = decode_block(&decoded_ptr, partial, &keys, &pool).unwrap();
        assert_eq!(recovered, payload);
    }
}
