//! Positional on-disk stripe schema. Keep the public JSON schema independent
//! of the authenticated metadata wire and never omit optional fields.
use crate::types::{Compression, FileBlock, PhysicalExtent, Shard, ShardLocation, StorageTier};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::path::PathBuf;

#[derive(Serialize, Deserialize)]
enum Location {
    HostPath { disk_id: String, relpath: PathBuf },
    RawExtent(PhysicalExtent),
}
impl From<ShardLocation> for Location {
    fn from(value: ShardLocation) -> Self {
        match value {
            ShardLocation::HostPath { disk_id, relpath } => Self::HostPath { disk_id, relpath },
            ShardLocation::RawExtent(extent) => Self::RawExtent(extent),
        }
    }
}
impl From<Location> for ShardLocation {
    fn from(value: Location) -> Self {
        match value {
            Location::HostPath { disk_id, relpath } => Self::HostPath { disk_id, relpath },
            Location::RawExtent(extent) => Self::RawExtent(extent),
        }
    }
}

#[derive(Serialize, Deserialize)]
struct WireShard {
    slot: usize,
    disk_id: String,
    location: Option<Location>,
    relpath: PathBuf,
    sha256: String,
    checksum_block_size: usize,
    subblock_sha256: Vec<String>,
    size: usize,
}
impl From<Shard> for WireShard {
    fn from(s: Shard) -> Self {
        Self {
            slot: s.slot,
            disk_id: s.disk_id,
            location: s.location.map(Into::into),
            relpath: s.relpath,
            sha256: s.sha256,
            checksum_block_size: s.checksum_block_size,
            subblock_sha256: s.subblock_sha256,
            size: s.size,
        }
    }
}
impl From<WireShard> for Shard {
    fn from(s: WireShard) -> Self {
        Self {
            slot: s.slot,
            disk_id: s.disk_id,
            location: s.location.map(Into::into),
            relpath: s.relpath,
            sha256: s.sha256,
            checksum_block_size: s.checksum_block_size,
            subblock_sha256: s.subblock_sha256,
            size: s.size,
        }
    }
}

#[derive(Serialize, Deserialize)]
struct WireBlock {
    layout_id: String,
    stripe_id: String,
    raw_offset: u64,
    raw_size: usize,
    raw_sha256: String,
    codec: Compression,
    encrypted: bool,
    nonce_hex: String,
    compressed_size: usize,
    shard_size: usize,
    shards: Vec<WireShard>,
    storage_class: StorageTier,
}
impl From<FileBlock> for WireBlock {
    fn from(b: FileBlock) -> Self {
        Self {
            layout_id: b.layout_id,
            stripe_id: b.stripe_id,
            raw_offset: b.raw_offset,
            raw_size: b.raw_size,
            raw_sha256: b.raw_sha256,
            codec: b.codec,
            encrypted: b.encrypted,
            nonce_hex: b.nonce_hex,
            compressed_size: b.compressed_size,
            shard_size: b.shard_size,
            shards: b.shards.into_iter().map(Into::into).collect(),
            storage_class: b.storage_class,
        }
    }
}
impl From<WireBlock> for FileBlock {
    fn from(b: WireBlock) -> Self {
        Self {
            layout_id: b.layout_id,
            stripe_id: b.stripe_id,
            raw_offset: b.raw_offset,
            raw_size: b.raw_size,
            raw_sha256: b.raw_sha256,
            codec: b.codec,
            encrypted: b.encrypted,
            nonce_hex: b.nonce_hex,
            compressed_size: b.compressed_size,
            shard_size: b.shard_size,
            shards: b.shards.into_iter().map(Into::into).collect(),
            storage_class: b.storage_class,
        }
    }
}

pub(super) fn serialize<S: Serializer>(
    value: &FileBlock,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    if serializer.is_human_readable() {
        value.serialize(serializer)
    } else {
        WireBlock::from(value.clone()).serialize(serializer)
    }
}
pub(super) fn deserialize<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<FileBlock, D::Error> {
    if deserializer.is_human_readable() {
        FileBlock::deserialize(deserializer)
    } else {
        WireBlock::deserialize(deserializer).map(Into::into)
    }
}
