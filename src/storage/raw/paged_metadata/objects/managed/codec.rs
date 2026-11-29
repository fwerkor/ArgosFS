//! Native Reed-Solomon whole-object encoding. The layout descriptor travels
//! with the current placement, independent of the namespace or old encoding.
use super::*;
use crate::data::erasure::RsCodec;
use crate::types::{Compression, Shard, StorageTier};

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ObjectLayout {
    pub data_shards: usize,
    pub parity_shards: usize,
    pub devices: Vec<String>,
    pub compression: Compression,
    pub compression_level: i32,
    pub tier: StorageTier,
}

fn layout_id(k: usize, m: usize) -> String {
    format!("managed-rs-v1:{k}:{m}")
}

pub(super) fn geometry(encoding: &FileBlock) -> Result<(usize, usize)> {
    let Some(tail) = encoding.layout_id.strip_prefix("managed-rs-v1:") else {
        return Err(ArgosError::IncompatibleFormat(
            "unknown managed object encoding".into(),
        ));
    };
    let (k, m) = tail
        .split_once(':')
        .ok_or_else(|| corrupt("invalid managed RS layout"))?;
    let k: usize = k
        .parse()
        .map_err(|_| corrupt("invalid managed RS data count"))?;
    let m: usize = m
        .parse()
        .map_err(|_| corrupt("invalid managed RS parity count"))?;
    let count = k
        .checked_add(m)
        .filter(|n| *n <= MAX_SHARDS)
        .ok_or_else(|| corrupt("managed RS shard count overflow"))?;
    if k == 0
        || count != encoding.shards.len()
        || layout_id(k, m) != encoding.layout_id
        || encoding.encrypted
        || encoding.raw_size == 0
        || encoding.raw_size > MAX_PAYLOAD
        || encoding.shard_size == 0
        || encoding
            .shard_size
            .checked_mul(count)
            .is_none_or(|n| n > MAX_PAYLOAD)
        || encoding.compressed_size == 0
        || encoding.compressed_size > encoding.shard_size * k
        || encoding
            .shards
            .iter()
            .enumerate()
            .any(|(i, s)| s.slot != i || s.size != encoding.shard_size)
    {
        return Err(corrupt("invalid managed RS geometry"));
    }
    Ok((k, m))
}

pub(super) fn encode(data: &[u8], layout: &ObjectLayout) -> Result<(FileBlock, Vec<Vec<u8>>)> {
    let k = layout.data_shards;
    let m = layout.parity_shards;
    let count = k
        .checked_add(m)
        .filter(|n| *n <= MAX_SHARDS)
        .ok_or_else(|| invalid("invalid managed RS shard count"))?;
    if data.is_empty()
        || data.len() > MAX_PAYLOAD
        || k == 0
        || layout.devices.len() != count
        || layout.devices.iter().collect::<BTreeSet<_>>().len() != count
    {
        return Err(invalid(
            "managed RS requires distinct devices and bounded nonempty data",
        ));
    }
    let compressed =
        crate::data::compression::compress(data, layout.compression, layout.compression_level)?;
    let shard_size = compressed.len().div_ceil(k);
    if shard_size
        .checked_mul(count)
        .is_none_or(|n| n > MAX_PAYLOAD)
    {
        return Err(invalid("encoded object exceeds payload budget"));
    }
    let mut padded = compressed.clone();
    padded.resize(shard_size * k, 0);
    let data_shards = padded
        .chunks_exact(shard_size)
        .map(<[u8]>::to_vec)
        .collect::<Vec<_>>();
    let shards = RsCodec::new(k, m)?.encode(&data_shards)?;
    let encoding = FileBlock {
        layout_id: layout_id(k, m),
        stripe_id: "managed-rs-v1".into(),
        raw_offset: 0,
        raw_size: data.len(),
        raw_sha256: hex::encode(Sha256::digest(data)),
        codec: layout.compression,
        encrypted: false,
        nonce_hex: String::new(),
        compressed_size: compressed.len(),
        shard_size,
        shards: shards
            .iter()
            .enumerate()
            .map(|(slot, bytes)| Shard {
                slot,
                disk_id: layout.devices[slot].clone(),
                location: None,
                relpath: Default::default(),
                sha256: hex::encode(Sha256::digest(bytes)),
                checksum_block_size: 0,
                subblock_sha256: Vec::new(),
                size: bytes.len(),
            })
            .collect(),
        storage_class: layout.tier,
    };
    geometry(&encoding)?;
    Ok((encoding, shards))
}

pub(super) fn decode(encoding: &FileBlock, shards: Vec<Option<Vec<u8>>>) -> Result<Vec<u8>> {
    let (k, m) = geometry(encoding)?;
    if shards.len() != k + m {
        return Err(corrupt("managed RS shard count mismatch"));
    }
    let recovered = RsCodec::new(k, m)?.reconstruct(shards)?;
    for (i, bytes) in recovered.iter().enumerate() {
        if bytes.len() != encoding.shard_size
            || hex::encode(Sha256::digest(bytes)) != encoding.shards[i].sha256
        {
            return Err(ArgosError::Checksum(
                "managed RS reconstructed shard mismatch".into(),
            ));
        }
    }
    let mut compressed = recovered.into_iter().take(k).flatten().collect::<Vec<_>>();
    compressed.truncate(encoding.compressed_size);
    // Limit decompression by authenticated logical size (including malformed
    // compressed streams). No unbounded decode_all or size-prefixed LZ4.
    let data = match encoding.codec {
        Compression::None => compressed,
        Compression::Lz4 => {
            if compressed.len() < 4
                || u32::from_le_bytes(compressed[..4].try_into().unwrap()) as usize
                    != encoding.raw_size
            {
                return Err(corrupt("managed LZ4 size mismatch"));
            }
            lz4_flex::block::decompress(&compressed[4..], encoding.raw_size)
                .map_err(|_| corrupt("managed LZ4 decode failed"))?
        }
        Compression::Zstd => zstd::bulk::decompress(&compressed, encoding.raw_size)
            .map_err(|_| corrupt("managed Zstd decode failed"))?,
    };
    if data.len() != encoding.raw_size || hex::encode(Sha256::digest(&data)) != encoding.raw_sha256
    {
        return Err(ArgosError::Checksum(
            "managed RS object content mismatch".into(),
        ));
    }
    Ok(data)
}

pub(super) fn decode_full(encoding: &FileBlock, shards: &[Vec<u8>]) -> Result<Vec<u8>> {
    decode(encoding, shards.iter().cloned().map(Some).collect())
}

impl ManagedObjectGraph {
    pub fn write_plain(
        &mut self,
        view: &str,
        key: BlockKey,
        data: &[u8],
        layout: &ObjectLayout,
    ) -> Result<u64> {
        let (encoding, shards) = encode(data, layout)?;
        self.write_new(view, key, encoding, &shards, decode_full)
    }

    /// Read through current placement and reconstruct any missing or damaged
    /// shards within the encoding's parity budget. Metadata failures still
    /// fail closed; the decoder cannot turn them into data erasures.
    pub fn read_plain(&self, view: &str, key: BlockKey) -> Result<Option<Vec<u8>>> {
        self.graph.read_verified(view, key, |encoding| {
            decode(encoding, self.read_shards(encoding)?)
        })
    }

    /// Re-encode an existing verified object using a different layout,
    /// codec or tier. The selected view's mapping and all other view roots
    /// remain unchanged. Old placements stay allocated until retirement.
    pub fn reencode(&mut self, view: &str, key: BlockKey, layout: &ObjectLayout) -> Result<()> {
        let object = self
            .resolve(view, key)?
            .ok_or_else(|| ArgosError::NotFound("object mapping".into()))?;
        let data = self
            .read_plain(view, key)?
            .ok_or_else(|| corrupt("object mapping disappeared"))?;
        let (encoding, shards) = encode(&data, layout)?;
        self.relocate(
            object.id,
            object.placement.revision,
            encoding,
            &shards,
            decode_full,
        )
    }
}
